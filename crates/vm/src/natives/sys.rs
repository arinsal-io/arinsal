//! VM-facing system native bindings: statistics and literal retirement.
//!
//! Return shapes follow OTP-29.1.1's `statistics_1` and `system_info_1`.

use crate::process::Message;
use crate::{Process, VmError};
use arinsal_beamasm::ProcessHeader;
use arinsal_pterm::RetiredArea;
use arinsal_sched::RunCtx;
use arinsal_term::{
    FragmentIndex, HeapReservation, SharedCopyCache, Term, TermBuilder, TermKind, copy_term,
    copy_term_preserving_sharing_with_cache, global_atoms, pflags,
};
use std::collections::HashSet;
use std::io::Write;
use std::sync::atomic::{AtomicI32, AtomicI64, AtomicU32, AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::Instant;

static BIF_RETURN_TRAP_EXPORT: OnceLock<arinsal_term::ExportEntry> = OnceLock::new();
static BIF_HANDLE_SIGNALS_RETURN_EXPORT: OnceLock<arinsal_term::ExportEntry> = OnceLock::new();
static SYSTEM_FLAG_SCHEDULER_WALL_TIME_EXPORT: OnceLock<&'static arinsal_term::ExportEntry> =
    OnceLock::new();
static AWAIT_MICROSTATE_MODIFICATIONS_EXPORT: OnceLock<&'static arinsal_term::ExportEntry> =
    OnceLock::new();
static GATHER_MICROSTATE_RESULT_EXPORT: OnceLock<&'static arinsal_term::ExportEntry> =
    OnceLock::new();
static AWAIT_RESULT_EXPORT: OnceLock<&'static arinsal_term::ExportEntry> = OnceLock::new();

/// Initialize the hidden and public continuation exports owned by `bif.c`.
// Port of erts/emulator/beam/bif.c (erts_init_bif), OTP-29.1.1.
pub(crate) fn init_trap_exports() {
    crate::bif_traps::init_hidden_export(
        &BIF_RETURN_TRAP_EXPORT,
        "erlang",
        "bif_return_trap",
        2,
        crate::bif_table::bif!(bif_return_trap_2),
    );
    crate::bif_traps::init_hidden_export(
        &BIF_HANDLE_SIGNALS_RETURN_EXPORT,
        "erlang",
        "bif_handle_signals_return",
        2,
        crate::bif_table::bif!(bif_handle_signals_return_2),
    );
    crate::bif_traps::init_export_ref(
        &SYSTEM_FLAG_SCHEDULER_WALL_TIME_EXPORT,
        "erts_internal",
        "system_flag_scheduler_wall_time",
        1,
    );
    crate::bif_traps::init_export_ref(
        &AWAIT_MICROSTATE_MODIFICATIONS_EXPORT,
        "erts_internal",
        "await_microstate_accounting_modifications",
        3,
    );
    crate::bif_traps::init_export_ref(
        &GATHER_MICROSTATE_RESULT_EXPORT,
        "erts_internal",
        "gather_microstate_accounting_result",
        2,
    );
    crate::bif_traps::init_export_ref(&AWAIT_RESULT_EXPORT, "erts_internal", "await_result", 1);
}

pub(crate) fn bif_return_trap_export() -> &'static arinsal_term::ExportEntry {
    BIF_RETURN_TRAP_EXPORT
        .get()
        .expect("bif_return_trap_export initialized by erl_init")
}

pub(crate) fn await_result_export() -> &'static arinsal_term::ExportEntry {
    AWAIT_RESULT_EXPORT
        .get()
        .copied()
        .expect("await_result export initialized by erl_init")
}

pub(crate) fn bif_handle_signals_return_export() -> &'static arinsal_term::ExportEntry {
    BIF_HANDLE_SIGNALS_RETURN_EXPORT
        .get()
        .expect("bif_handle_signals_return_export initialized by erl_init")
}

pub(crate) fn system_flag_scheduler_wall_time_export() -> &'static arinsal_term::ExportEntry {
    SYSTEM_FLAG_SCHEDULER_WALL_TIME_EXPORT
        .get()
        .copied()
        .expect("system_flag_scheduler_wall_time initialized by erl_init")
}

pub(crate) fn await_microstate_modifications_export() -> &'static arinsal_term::ExportEntry {
    AWAIT_MICROSTATE_MODIFICATIONS_EXPORT
        .get()
        .copied()
        .expect("await_microstate_accounting_modifications initialized by erl_init")
}

pub(crate) fn gather_microstate_result_export() -> &'static arinsal_term::ExportEntry {
    GATHER_MICROSTATE_RESULT_EXPORT
        .get()
        .copied()
        .expect("gather_microstate_accounting_result initialized by erl_init")
}

#[path = "alloc_atoms.rs"]
mod alloc_atoms;
#[path = "alloc_info.rs"]
pub(crate) mod alloc_info;

// Header subtags from arinsal-term/src/lib.rs. They are crate-private there.
const ARITY: u64 = 0x00;
const FUN: u64 = 0x14;
const RECORD: u64 = 0x1c;
const SUB_BITS: u64 = 0x24;
const MAP: u64 = 0x2c;

#[derive(Clone)]
struct SchedBase {
    started: Instant,
    active_ns: Vec<u64>,
}
/// Clock origins captured when the VM boots and copied into its runtime.
#[derive(Clone, Copy)]
pub(crate) struct StatisticsOrigins {
    cpu_ns: u64,
    wall: Instant,
}

impl StatisticsOrigins {
    pub(crate) fn now() -> Self {
        Self {
            cpu_ns: cpu_ns(),
            wall: Instant::now(),
        }
    }
}

/// The origins `statistics(runtime)` and `statistics(wall_clock)` count from: erts takes them
/// once at start (erl_time_sup.c erts_init_time_sup / erl_bif_info.c `erts_runtime_elapsed_both`
/// and `wall_clock` start values) and keeps them as globals.
static ERTS_STATISTICS_ORIGINS: std::sync::OnceLock<StatisticsOrigins> = std::sync::OnceLock::new();

/// The statistics origins [`initialize_statistics_origins`] took at start.
pub(crate) fn erts_statistics_origins() -> StatisticsOrigins {
    *ERTS_STATISTICS_ORIGINS
        .get()
        .expect("erl_start took the statistics origins")
}

/// Initialize clock origins before a VM can execute code: once per OS process, as erts'
/// erl_start does (erts_init_time_sup, erts_late_init_external).
pub(crate) fn initialize_statistics_origins() {
    ERTS_STATISTICS_ORIGINS.get_or_init(|| {
        arinsal_sched::erl_time_sup::initialize_time_origin();
        // erts_late_init_external: the node hash of LOCAL_EXT reads the time offset and clock
        // here.
        arinsal_external::erts_late_init_external(
            arinsal_sched::erl_time_sup::time_offset_nanos_value()
                .expect("the system time offset is available") as i64,
            arinsal_sched::erl_time_sup::monotonic_time_raw_nanos() as u32,
        );
        StatisticsOrigins::now()
    });
}

/// Record a collection in the runtime statistics.
pub(crate) fn after_collection(process: &mut Process, collections: u64, words_reclaimed: u64) {
    let flags = runtime_state(process);
    flags.gc_count.fetch_add(collections, Ordering::Relaxed);
    flags.gc_words.fetch_add(words_reclaimed, Ordering::Relaxed);
}

/// The next action of `handle_cla`; a yield keeps the signal and its resume markers alive.
pub(crate) enum HandleClaResult {
    Yield { cnt: i32 },
    Complete { result: Term, cnt: i32 },
}

/// Handle `ERTS_SIG_Q_OP_CLA` while retaining its signal-owned resume markers.
// Port of erts/emulator/beam/erl_proc_sig_queue.c:8128 (`handle_cla`), OTP-29.1.1.
pub(crate) fn handle_cla(
    process: &mut Process,
    request: &mut arinsal_sched::LiteralAreaCopyRequest<Message>,
    limit: i32,
) -> Result<HandleClaResult, VmError> {
    let store = process.persistent_terms;
    let Some(area) = store.retired_area(request.area_id) else {
        return Ok(HandleClaResult::Complete {
            result: Term::atom(arinsal_term::atoms::OK),
            cnt: 1,
        });
    };

    let resumed_after_root_yield = request.yield_data.is_some();
    let mut cnt = 1_i32;
    if !resumed_after_root_yield {
        // `handle_cla` first makes the messages before this signal self-contained.
        let work = process
            .inbox
            .copy_literal_area_references(&mut process.heap, &area)?;
        cnt = cnt.saturating_add(
            (work.messages_scanned / 25)
                .saturating_add(work.words_scanned / 128)
                .min(i32::MAX as usize) as i32,
        );
        if work.messages_copied != 0 {
            cnt = cnt.saturating_add(
                (work.words_scanned / 128)
                    .saturating_add(work.words_copied / 16)
                    .min(i32::MAX as usize) as i32,
            );
        }
    }

    cnt = cnt.saturating_add(1);
    let reds = erts_check_copy_literals_gc_need_max_reds(process);
    if reds > crate::process::CONTEXT_REDS {
        return Ok(HandleClaResult::Complete {
            result: Term::atom(arinsal_term::atoms::CHECK_GC),
            cnt,
        });
    }
    if !resumed_after_root_yield && cnt.saturating_add(reds.saturating_mul(4)) > limit {
        request
            .yield_data
            .get_or_insert_with(|| Box::new(arinsal_sched::YieldAdjMsgQ::default()));
        return Ok(HandleClaResult::Yield { cnt });
    }

    // `erts_check_copy_literals_gc_need` defers its scan while GC is disabled.
    if !process.heap.gc_enabled() {
        return Ok(HandleClaResult::Complete {
            result: Term::atom(arinsal_term::atoms::NEED_GC),
            cnt: cnt.saturating_add(crate::process::CONTEXT_REDS * 4),
        });
    }

    let (has_roots, scan_reds) = check_copy_literal_area_gc_need(process, &area);
    if has_roots {
        Ok(HandleClaResult::Complete {
            result: Term::atom(arinsal_term::atoms::NEED_GC),
            cnt: cnt.saturating_add(scan_reds.saturating_mul(4)),
        })
    } else {
        store.acknowledge_copied(request.area_id, 0);
        Ok(HandleClaResult::Complete {
            result: Term::atom(arinsal_term::atoms::OK),
            cnt: cnt.saturating_add(scan_reds.saturating_mul(4)),
        })
    }
}

/// Handle a dirty literal-copy system task.
// Port of erts/emulator/beam/erl_process.c:11144-11170 (`F_DIRTY_CHECK_CLA`), OTP-29.1.1.
pub(crate) fn copy_literal_area(
    process: &mut Process,
    ctx: &mut RunCtx<'_, crate::Process>,
    area_id: u64,
    request: Message,
    how: arinsal_sched::LiteralCopyHow,
    requester: arinsal_sched::Pid,
) -> Result<(), VmError> {
    let store = process.persistent_terms;
    let Some(area) = store.retired_area(area_id) else {
        reply_literal_area_copy(ctx, request, requester, Term::atom(arinsal_term::atoms::OK))?;
        return Ok(());
    };

    // `check_gc` always reaches the dirty-scheduler scan; `need_gc` already scanned in `handle_cla`.
    let has_roots = how == arinsal_sched::LiteralCopyHow::NeedGc
        || check_copy_literal_area_gc_need(process, &area).0;
    if has_roots {
        let live_x = crate::process::switched_out_live(process);
        let hibernated = process.hibernated();
        let copied = rewrite_roots(process, live_x, std::slice::from_ref(&area))?;
        process.heap.request_full_sweep();
        process.force_gc_live(live_x);
        if hibernated {
            // Port of erts/emulator/beam/erl_gc.c:1387 (`erts_garbage_collect_literals`), OTP-29.1.1.
            process.garbage_collect_hibernate(live_x);
        }
        store.acknowledge_copied(area_id, u64::from(copied));
    } else {
        store.acknowledge_copied(area_id, 0);
    }
    reply_literal_area_copy(ctx, request, requester, Term::atom(arinsal_term::atoms::OK))?;
    Ok(())
}

// Return whether the scan found a literal root and the reductions charged by erts.
// Port of erts/emulator/beam/beam_bif_load.c:1012-1113 (`erts_check_copy_literals_gc_need`), OTP-29.1.1.
fn check_copy_literal_area_gc_need(process: &mut Process, area: &RetiredArea) -> (bool, i32) {
    let exception_value = crate::native_hooks::from_raw(process.heap.abi.exc.fvalue);
    if area.contains(exception_value) {
        process.heap.abi.exc.freason = arinsal_beamasm::exc::EXC_NULL;
        process.heap.abi.exc.fvalue = 0;
        process.heap.abi.ftrace = 0;
    }
    let mut scanned = 1_usize;
    let (found, words) = process
        .heap
        .copy_literal_stack_reference(|term| area.contains(term));
    scanned = scanned.saturating_add(words);
    if found {
        return (true, literal_scan_reds(scanned));
    }
    let (found, words) = process
        .heap
        .copy_literal_young_heap_reference(|term| area.contains(term));
    scanned = scanned.saturating_add(words);
    if found {
        return (true, literal_scan_reds(scanned));
    }
    let (found, words) = process
        .heap
        .copy_literal_abandoned_heap_reference(|term| area.contains(term));
    scanned = scanned.saturating_add(words);
    if found {
        return (true, literal_scan_reds(scanned));
    }
    let (found, words) = process
        .heap
        .copy_literal_old_heap_reference(|term| area.contains(term));
    scanned = scanned.saturating_add(words);
    if found {
        return (true, literal_scan_reds(scanned));
    }
    if let Some(dictionary) = process.dictionary.as_ref() {
        let words = dictionary.literal_scan_words();
        scanned = scanned.saturating_add(words);
        if dictionary
            .entries()
            .any(|(key, value)| area.contains(key) || area.contains(value))
        {
            return (true, literal_scan_reds(scanned));
        }
    }
    let (found, words) = process
        .heap
        .copy_literal_heap_fragments_reference(|term| area.contains(term));
    scanned = scanned.saturating_add(words);
    if found {
        return (true, literal_scan_reds(scanned));
    }
    let (found, words) = process
        .heap
        .copy_literal_message_fragments_reference(|term| area.contains(term));
    scanned = scanned.saturating_add(words);
    if found {
        return (true, literal_scan_reds(scanned));
    }
    let live = crate::process::switched_out_live(process);
    scanned = scanned.saturating_add(live);
    if process.x[..live]
        .iter()
        .copied()
        .any(|term| area.contains(term))
    {
        return (true, literal_scan_reds(scanned));
    }
    if let Some(result) = process
        .cold
        .as_ref()
        .and_then(|cold| cold.persistent_get_all.as_ref())
        .map(|state| state.result)
    {
        scanned = scanned.saturating_add(1);
        if area.contains(result) {
            return (true, literal_scan_reds(scanned));
        }
    }
    (false, literal_scan_reds(scanned))
}

fn literal_scan_reds(scanned: usize) -> i32 {
    scanned
        .saturating_sub(1)
        .div_euclid(512)
        .saturating_add(1)
        .min(crate::process::CONTEXT_REDS as usize) as i32
}

/// Estimate the root scan in `ERTS_CLA_SCAN_WORDS_PER_RED`, capped at one over the slice limit.
// Port of erts/emulator/beam/beam_bif_load.c:976 (`erts_check_copy_literals_gc_need_max_reds`), OTP-29.1.1.
fn erts_check_copy_literals_gc_need_max_reds(process: &Process) -> i32 {
    let words = 1_usize
        .saturating_add(process.heap.literal_scan_words())
        .saturating_add(
            process
                .dictionary
                .as_ref()
                .map_or(0, |dictionary| dictionary.literal_scan_words()),
        );
    words
        .div_ceil(512)
        .min((crate::process::CONTEXT_REDS + 1) as usize) as i32
}

/// Complete a collector request for a process that has already started exiting.
pub(crate) fn reply_exiting_literal_area(
    _process: &mut Process,
    ctx: &mut RunCtx<'_, crate::Process>,
    request: Message,
    requester: arinsal_sched::Pid,
) -> Result<(), VmError> {
    reply_literal_area_copy(ctx, request, requester, Term::atom(arinsal_term::atoms::OK))
}

/// Complete a request when the target exited before the scheduler accepted its signal.
pub(crate) fn reply_failed_literal_area_request(
    _process: &mut Process,
    ctx: &mut RunCtx<'_, crate::Process>,
    area: Term,
    how: arinsal_sched::LiteralCopyHow,
    target: arinsal_sched::Pid,
) -> Result<(), VmError> {
    // Port of erts/emulator/beam/erl_proc_sig_queue.c:3480-3482
    // (erts_proc_sig_send_cla_request), OTP-29.1.1: the reply goes back to the requester.
    let request = Message::literal_copy_request(area, how, target)?;
    let requester = ctx.pid();
    reply_literal_area_copy(ctx, request, requester, Term::atom(arinsal_term::atoms::OK))
}

pub(crate) fn reply_literal_area_copy(
    ctx: &mut RunCtx<'_, crate::Process>,
    request: Message,
    requester: arinsal_sched::Pid,
    result: Term,
) -> Result<(), VmError> {
    // A reply to an exited requester is dropped, like any message to a dead process.
    match ctx.send(requester, request.literal_copy_reply(result)?) {
        Ok(()) | Err(arinsal_sched::Error::NoProcess) => Ok(()),
        Err(error) => Err(VmError::Unsupported(format!(
            "literal-copy response: {error}"
        ))),
    }
}

/// `erlang:display/1`.
// Port of erts/emulator/beam/bif.c:4144 (display_1), OTP-29.1.1.
pub(crate) extern "C" fn display_1(c_p: *mut ProcessHeader, reg: *mut u64, i: u64) -> u64 {
    let [term] = crate::bif_table::bif_args::<1>(reg);
    crate::natives::bif::bif_ret(c_p, i, display(term))
}

/// `erlang:display_string/2`: every failure is `BIF_ERROR(BIF_P, BADARG)`.
// Port of erts/emulator/beam/bif.c:4192 (display_string_2), OTP-29.1.1.
pub(crate) extern "C" fn display_string_2(c_p: *mut ProcessHeader, reg: *mut u64, _i: u64) -> u64 {
    let args = crate::bif_table::bif_args::<2>(reg);
    match display_string(&args) {
        Ok(()) => crate::native_hooks::raw(Term::atom(arinsal_term::atoms::TRUE)),
        Err(()) => crate::natives::bif::bif_badarg(c_p),
    }
}

/// `erts_internal:term_to_string/2`.
// Port of erts/emulator/beam/bif.c:4156 (erts_internal_term_to_string_2), OTP-29.1.1.
pub(crate) extern "C" fn term_to_string_2(c_p: *mut ProcessHeader, reg: *mut u64, i: u64) -> u64 {
    let args = crate::bif_table::bif_args::<2>(reg);
    let Some(process) = crate::native_hooks::process_from_header(c_p) else {
        return 0;
    };
    let result = term_to_string(process, &args);
    crate::natives::bif::bif_ret(c_p, i, result)
}

// Port of erts/emulator/beam/beam_common.c (erts_current_reductions: `REDS_IN(c_p) -
// FCALLS - virtual_reds`), OTP-29.1.1.
fn current_reductions(process: &Process) -> u64 {
    u64::try_from(
        process
            .x
            .reds_in()
            .saturating_sub(process.heap.abi.fcalls)
            .saturating_sub(i32::try_from(process.sched_virtual_reds()).unwrap_or(i32::MAX)),
    )
    .unwrap_or(0)
}

/// `erlang:system_flag/2`; the scheduler-data items reach `esdp` through
/// `erts_proc_sched_data(c_p)`.
// Port of erts/emulator/beam/bif.c:4972 (system_flag_2), OTP-29.1.1.
pub(crate) extern "C" fn system_flag_2(c_p: *mut ProcessHeader, reg: *mut u64, i: u64) -> u64 {
    let args = crate::bif_table::bif_args::<2>(reg);
    let Some(process) = crate::native_hooks::process_from_header(c_p) else {
        return 0;
    };
    let result = arinsal_sched::erts_proc_sched_data(process, |process, esdp| {
        system_flag(process, esdp, &args)
    })
    .expect("a BIF runs on a scheduler (erts_proc_sched_data asserts esdp)");
    crate::natives::bif::bif_ret(c_p, i, result)
}

/// `erts_internal:scheduler_wall_time/1`: any term other than `true` disables accounting;
/// the previous flag is returned.
// Port of erts/emulator/beam/bif.c:5306 (erts_internal_scheduler_wall_time_1), OTP-29.1.1.
pub(crate) extern "C" fn scheduler_wall_time_1(
    c_p: *mut ProcessHeader,
    reg: *mut u64,
    i: u64,
) -> u64 {
    let [enable] = crate::bif_table::bif_args::<1>(reg);
    let Some(process) = crate::native_hooks::process_from_header(c_p) else {
        return 0;
    };
    let result = arinsal_sched::erts_proc_sched_data(process, |process, esdp| {
        set_scheduler_wall_enabled(process, esdp, atom_name(enable) == Some("true"))
    })
    .expect("a BIF runs on a scheduler (erts_proc_sched_data asserts esdp)");
    crate::natives::bif::bif_ret(c_p, i, result)
}

/// `erlang:bif_return_trap/2`, the continuation of `ERTS_BIF_YIELD_RETURN`.
// Port of erts/emulator/beam/bif.c:5431-5450 (bif_return_trap), OTP-29.1.1.
pub(crate) extern "C" fn bif_return_trap_2(c_p: *mut ProcessHeader, reg: *mut u64, i: u64) -> u64 {
    let [value, tag] = crate::bif_table::bif_args::<2>(reg);
    let Some(process) = crate::native_hooks::process_from_header(c_p) else {
        return 0;
    };
    crate::natives::bif::bif_ret(c_p, i, bif_return_trap(process, &[value, tag]))
}

fn bif_return_trap(process: &mut Process, args: &[Term]) -> Result<Term, VmError> {
    let [value, tag] = args else {
        return Err(badarg());
    };
    if *tag == crate::atom_cache::put("multi_scheduling") {
        let state = multi_scheduling_state(process);
        if state == "enabled" {
            Err(VmError::Unsupported(
                "bif_return_trap: unexpected multi scheduling block state".into(),
            ))
        } else {
            Ok(crate::atom_cache::put(state))
        }
    } else {
        Ok(*value)
    }
}

/// `erlang:bif_handle_signals_return/2`, the trap export of `ERTS_BIF_HANDLE_SIGNALS_FROM_RETURN`.
// Port of erts/emulator/beam/bif.c:5452-5498 (`bif_handle_signals_return`) and bif.h:527-528,
// OTP-29.1.1.
pub(crate) extern "C" fn bif_handle_signals_return_2(
    c_p: *mut ProcessHeader,
    reg: *mut u64,
    i: u64,
) -> u64 {
    let [from, value] = crate::bif_table::bif_args::<2>(reg);
    let Some(process) = crate::native_hooks::process_from_header(c_p) else {
        return 0;
    };
    let result = crate::natives::bif::with_sched(process, reg, |_vm, process, ctx| {
        process.bif_handle_signals_return(ctx, from, value)
    })
    .flatten();
    crate::natives::bif::bif_ret(c_p, i, result)
}

/// `ERTS_BIF_HANDLE_SIGNALS_FROM_RETURN`: `BIF_TRAP2` to `bif_handle_signals_return/2`.
// Port of erts/emulator/beam/bif.h:527-528, OTP-29.1.1.
#[cold]
#[inline(never)]
pub(crate) fn handle_signals_from_return(
    _process: &mut crate::Process,
    from: Term,
    value: Term,
) -> VmError {
    VmError::TrapExport(crate::ExportTrap::new(
        bif_handle_signals_return_export(),
        vec![from, value],
    ))
}

/// A persistent-term BIF that updates the table: `put/2`, `put_new/2`, `erase/1`,
/// `erts_internal:erase_persistent_terms/0`.
// Port of erts/emulator/beam/erl_bif_persistent.c:258-300 (persistent_term_put_2), :420-540
// (persistent_term_erase_1), :545-575 (erts_internal_erase_persistent_terms_0), OTP-29.1.1.
fn persistent_update(
    process: &mut Process,
    esdp: &arinsal_sched::ErtsSchedulerData<crate::Process>,
    bif_number: usize,
    args: &[Term],
    update: impl FnOnce(&arinsal_pterm::Store) -> Result<Term, VmError>,
) -> Result<Term, VmError> {
    let store = process.persistent_terms;
    let pid = process.self_pid().expect("a running BIF process has a pid");
    let owner = persistent_owner(pid);
    // ERTS_BIF_YIELDn(BIF_TRAP_EXPORT(...)) while another process holds the permission.
    if !store.try_seize_update_permission(owner) {
        crate::bif_traps::vbump_all_reds(process);
        return Err(VmError::TrapExport(crate::ExportTrap::new(
            crate::bif_table::trap_export(bif_number),
            args.to_vec(),
        )));
    }
    let before = PersistentTermUpdate::snapshot(store);
    let value = match update(store) {
        Ok(value) => value,
        Err(error) => {
            store.release_update_permission(owner);
            return Err(error);
        }
    };
    if !before.published() {
        // Nothing changed: BIF_RET without waiting for thread progress.
        store.release_update_permission(owner);
        return Ok(value);
    }
    if store.retired_generation() != before.retired {
        // Port of erts/emulator/beam/beam_bif_load.c:2341 (erts_queue_release_literals),
        // OTP-29.1.1: every queued area sends `copy_literals` to the collector.
        wake_literal_collector(process, esdp);
    }
    // erts_schedule_thr_prgr_later_op(table_updater, ...), suspend_updater(BIF_P) and
    // ERTS_BIF_YIELD_RETURN(BIF_P, Result): table_updater frees the old table, releases the
    // permission and resumes the updater once every scheduler has passed a progress point;
    // the updater then returns the result through bif_return_trap.
    let runtime = process
        .runtime
        .expect("a persistent-term BIF runs inside its runtime");
    crate::suspend::suspend_self(process);
    runtime
        .persistent_term_resume_pid
        .store(pid.data(), std::sync::atomic::Ordering::Release);
    runtime
        .persistent_term_resume_owner
        .store(owner, std::sync::atomic::Ordering::Release);
    arinsal_sched::RunCtx::with_current(esdp, |ctx| {
        ctx.erts_schedule_thr_prgr_later_op(
            persistent_table_updater,
            runtime as *const crate::process::Runtime as *mut (),
            runtime.persistent_term_later_op.as_list_node(),
        )
    })
    .expect("a persistent-term BIF runs a process on this scheduler");
    crate::bif_traps::vbump_all_reds(process);
    Err(VmError::TrapExport(crate::ExportTrap::new(
        bif_return_trap_export(),
        vec![value, Term::atom(arinsal_term::atoms::UNDEFINED)],
    )))
}

/// Port of erts/emulator/beam/erl_bif_persistent.c (`table_updater`), OTP-29.1.1.
fn persistent_table_updater(data: *mut ()) {
    let runtime = crate::code_ix::later_data::<crate::process::Runtime>(data);
    let owner = runtime
        .persistent_term_resume_owner
        .swap(0, std::sync::atomic::Ordering::AcqRel);
    runtime.persistent_terms.reclaim_old_tables();
    runtime.persistent_terms.release_update_permission(owner);
    let pid = arinsal_sched::Pid::from_data(
        runtime
            .persistent_term_resume_pid
            .swap(0, std::sync::atomic::Ordering::AcqRel),
    );
    crate::natives::code::resume_suspended(runtime, pid);
}

fn persistent_system_limit() -> VmError {
    VmError::Trap(crate::exceptions::Trap::error(Term::atom(
        arinsal_term::atoms::SYSTEM_LIMIT,
    )))
}

/// `persistent_term:put/2`.
// Port of erts/emulator/beam/erl_bif_persistent.c (persistent_term_put_2), OTP-29.1.1.
pub(crate) extern "C" fn persistent_term_put_2(
    c_p: *mut ProcessHeader,
    reg: *mut u64,
    i: u64,
) -> u64 {
    crate::natives::bif::bif_sched::<2>(c_p, reg, i, |_vm, process, ctx, args| {
        persistent_term_put_2_body(process, ctx, &args)
    })
}

fn persistent_term_put_2_body(
    process: &mut Process,
    ctx: &mut RunCtx<'_, crate::Process>,
    args: &[Term],
) -> Result<Term, VmError> {
    let [key, value] = args else {
        return Err(badarg());
    };
    persistent_update(
        process,
        ctx.esdp(),
        crate::bif_table::BIF_PERSISTENT_TERM_PUT_2,
        args,
        |store| {
            store
                .put(*key, *value)
                .map_err(|_| persistent_system_limit())?;
            Ok(Term::atom(arinsal_term::atoms::OK))
        },
    )
}

/// `persistent_term:put_new/2`.
// Port of erts/emulator/beam/erl_bif_persistent.c (persistent_term_put_new_2), OTP-29.1.1.
pub(crate) extern "C" fn persistent_term_put_new_2(
    c_p: *mut ProcessHeader,
    reg: *mut u64,
    i: u64,
) -> u64 {
    crate::natives::bif::bif_sched::<2>(c_p, reg, i, |_vm, process, ctx, args| {
        persistent_term_put_new_2_body(process, ctx, &args)
    })
}

fn persistent_term_put_new_2_body(
    process: &mut Process,
    ctx: &mut RunCtx<'_, crate::Process>,
    args: &[Term],
) -> Result<Term, VmError> {
    let [key, value] = args else {
        return Err(badarg());
    };
    persistent_update(
        process,
        ctx.esdp(),
        crate::bif_table::BIF_PERSISTENT_TERM_PUT_NEW_2,
        args,
        |store| {
            if !store
                .put_new(*key, *value)
                .map_err(|_| persistent_system_limit())?
            {
                return Err(badarg());
            }
            Ok(Term::atom(arinsal_term::atoms::OK))
        },
    )
}

/// `persistent_term:get/0`.
// Port of erts/emulator/beam/erl_bif_persistent.c (persistent_term_get_0), OTP-29.1.1.
pub(crate) extern "C" fn persistent_term_get_0(
    c_p: *mut ProcessHeader,
    reg: *mut u64,
    i: u64,
) -> u64 {
    crate::natives::bif::bif_process::<0>(c_p, reg, i, |process, _args| get_all_step(process))
}

/// `persistent_term:get/1`.
// Port of erts/emulator/beam/erl_bif_persistent.c (persistent_term_get_1), OTP-29.1.1.
pub(crate) extern "C" fn persistent_term_get_1(
    c_p: *mut ProcessHeader,
    reg: *mut u64,
    i: u64,
) -> u64 {
    let [key] = crate::bif_table::bif_args::<1>(reg);
    let Some(process) = crate::native_hooks::process_from_header(c_p) else {
        return 0;
    };
    match process.persistent_terms.get(key) {
        Some(value) => crate::native_hooks::raw(value),
        None => crate::natives::bif::bif_ret(c_p, i, Err(badarg())),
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
    crate::native_hooks::raw(process.persistent_terms.get(key).unwrap_or(default))
}

/// `persistent_term:erase/1`.
// Port of erts/emulator/beam/erl_bif_persistent.c (persistent_term_erase_1), OTP-29.1.1.
pub(crate) extern "C" fn persistent_term_erase_1(
    c_p: *mut ProcessHeader,
    reg: *mut u64,
    i: u64,
) -> u64 {
    crate::natives::bif::bif_sched::<1>(c_p, reg, i, |_vm, process, ctx, args| {
        persistent_term_erase_1_body(process, ctx, &args)
    })
}

fn persistent_term_erase_1_body(
    process: &mut Process,
    ctx: &mut RunCtx<'_, crate::Process>,
    args: &[Term],
) -> Result<Term, VmError> {
    let [key] = args else { return Err(badarg()) };
    persistent_update(
        process,
        ctx.esdp(),
        crate::bif_table::BIF_PERSISTENT_TERM_ERASE_1,
        args,
        |store| {
            Ok(Term::atom(if store.erase(*key) {
                arinsal_term::atoms::TRUE
            } else {
                arinsal_term::atoms::FALSE
            }))
        },
    )
}

/// `persistent_term:info/0`.
// Port of erts/emulator/beam/erl_bif_persistent.c (persistent_term_info_0), OTP-29.1.1.
pub(crate) extern "C" fn persistent_term_info_0(
    c_p: *mut ProcessHeader,
    reg: *mut u64,
    i: u64,
) -> u64 {
    crate::natives::bif::bif_process::<0>(c_p, reg, i, |process, _| persistent_term_info(process))
}

fn persistent_term_info(process: &mut Process) -> Result<Term, VmError> {
    let (count, memory) = process.persistent_terms.info();
    let mut heap = arinsal_bifs::ProcessHeapHandle(&mut process.heap);
    (|| {
        let count = TermBuilder::new(&mut heap)
            .int_from_i128(count as i128)
            .map_err(|_| persistent_system_limit())?;
        let memory = TermBuilder::new(&mut heap)
            .int_from_i128(memory as i128)
            .map_err(|_| persistent_system_limit())?;
        arinsal_maps::from_list(
            &[
                (crate::atom_cache::put("count"), count),
                (crate::atom_cache::put("memory"), memory),
            ],
            &mut heap,
        )
        .map_err(|_| persistent_system_limit())
    })()
}

/// `erts_internal:erase_persistent_terms/0`.
// Port of erts/emulator/beam/erl_bif_persistent.c (erts_internal_erase_persistent_terms_0), OTP-29.1.1.
pub(crate) extern "C" fn erase_persistent_terms_0(
    c_p: *mut ProcessHeader,
    reg: *mut u64,
    i: u64,
) -> u64 {
    crate::natives::bif::bif_sched::<0>(c_p, reg, i, |_vm, process, ctx, args| {
        erase_persistent_terms_0_body(process, ctx, &args)
    })
}

fn erase_persistent_terms_0_body(
    process: &mut Process,
    ctx: &mut RunCtx<'_, crate::Process>,
    args: &[Term],
) -> Result<Term, VmError> {
    persistent_update(
        process,
        ctx.esdp(),
        crate::bif_table::BIF_ERTS_INTERNAL_ERASE_PERSISTENT_TERMS_0,
        args,
        |store| {
            store.clear();
            Ok(Term::atom(arinsal_term::atoms::TRUE))
        },
    )
}

/// Persistent-term table counters taken before an updating BIF runs.
pub(crate) struct PersistentTermUpdate {
    store: &'static arinsal_pterm::Store,
    updates: u64,
    retired: u64,
}

impl PersistentTermUpdate {
    pub(crate) fn snapshot(store: &'static arinsal_pterm::Store) -> Self {
        Self {
            store,
            updates: store.table_updates(),
            retired: store.retired_generation(),
        }
    }

    /// Whether a table update was published since the snapshot.
    pub(crate) fn published(&self) -> bool {
        self.store.table_updates() != self.updates
    }
}

// Port of erts/emulator/beam/beam_bif_load.c:1916 (wake area-switch wait), OTP-29.1.1.
pub(crate) fn wake_literal_collector(
    process: &Process,
    esdp: &arinsal_sched::ErtsSchedulerData<crate::Process>,
) {
    let store = process.persistent_terms;
    if !store.has_retired() {
        return;
    }
    let Some(pid) = process
        .runtime
        .as_ref()
        .and_then(|runtime| *runtime.literal_collector.lock().unwrap())
    else {
        return;
    };
    if let (Some(from), Ok(message)) = (
        process.self_pid(),
        Message::copy_from(Term::atom(arinsal_term::atoms::COPY_LITERALS)),
    ) {
        let _ = arinsal_sched::proc_queue_payload(
            esdp,
            from,
            pid,
            arinsal_sched::Payload::Message(message),
        );
    }
}

// Port of erts/emulator/beam/erl_bif_persistent.c:324 (persistent_term_get_0)
// and :831 (do_get_all), OTP-29.1.1.
fn get_all_step(process: &mut Process) -> Result<Term, VmError> {
    if process
        .cold
        .as_ref()
        .is_none_or(|cold| cold.persistent_get_all.is_none())
    {
        let snapshot = process.persistent_terms.snapshot();
        let remaining = snapshot.len();
        process.cold_mut().persistent_get_all =
            Some(Box::new(crate::proc_create::PersistentGetAll {
                snapshot,
                cursor: 0,
                remaining,
                result: Term::NIL,
            }));
    }

    // OTP's BIF chunk size is `ERTS_BIF_REDS_LEFT(c_p)`, which is also how
    // `erts_debug:set_internal_state(reds_left, ...)` steers this operation.
    let budget = process.heap.abi.fcalls.max(1) as usize;
    let mut copied = 0_usize;
    loop {
        let (remaining, next_entry, tail) = process
            .cold
            .as_ref()
            .and_then(|cold| cold.persistent_get_all.as_ref())
            .map(|state| {
                (
                    state.remaining,
                    state.snapshot.entry_from(state.cursor),
                    state.result,
                )
            })
            .ok_or_else(|| VmError::Unsupported("persistent get/0 continuation".into()))?;
        if remaining == 0 || copied >= budget {
            break;
        }
        let (next_cursor, (key, value)) = next_entry
            .ok_or_else(|| VmError::Unsupported("persistent get/0 snapshot entry".into()))?;
        let result = (|| {
            let mut heap = arinsal_bifs::ProcessHeapHandle(&mut process.heap);
            let key = copy_term(key, &mut heap).map_err(|_| {
                VmError::Trap(crate::exceptions::Trap::error(Term::atom(
                    arinsal_term::atoms::SYSTEM_LIMIT,
                )))
            })?;
            let pair = TermBuilder::new(&mut heap)
                .tuple(&[key, value])
                .map_err(|_| {
                    VmError::Trap(crate::exceptions::Trap::error(Term::atom(
                        arinsal_term::atoms::SYSTEM_LIMIT,
                    )))
                })?;
            TermBuilder::new(&mut heap).cons(pair, tail).map_err(|_| {
                VmError::Trap(crate::exceptions::Trap::error(Term::atom(
                    arinsal_term::atoms::SYSTEM_LIMIT,
                )))
            })
        })();
        match result {
            Ok(list) => {
                process
                    .cold_mut()
                    .persistent_get_all
                    .as_mut()
                    .expect("persistent get/0 continuation remains live")
                    .result = list;
            }
            Err(error) => {
                process.cold_mut().persistent_get_all = None;
                return Err(error);
            }
        }
        process
            .cold_mut()
            .persistent_get_all
            .as_mut()
            .expect("persistent get/0 continuation remains live")
            .cursor = next_cursor;
        process
            .cold_mut()
            .persistent_get_all
            .as_mut()
            .expect("persistent get/0 continuation remains live")
            .remaining -= 1;
        copied += 1;
    }

    let done = process
        .cold
        .as_ref()
        .and_then(|cold| cold.persistent_get_all.as_ref())
        .is_some_and(|state| state.remaining == 0);
    if done {
        let state = process
            .cold_mut()
            .persistent_get_all
            .take()
            .expect("persistent get/0 continuation remains live");
        Ok(state.result)
    } else {
        // BUMP_REDS on FCALLS; the slice folds it (`fold_fcalls`).
        process.heap.abi.fcalls -= i32::try_from(copied).unwrap_or(i32::MAX);
        crate::bif_traps::vbump_all_reds(process);
        Err(VmError::TrapExport(crate::ExportTrap::new(
            crate::bif_table::trap_export(crate::bif_table::BIF_PERSISTENT_TERM_GET_0),
            vec![],
        )))
    }
}

// Port of erts/emulator/beam/bif.c:4144 (display_1) and :4156
// (erts_internal_term_to_string_2), OTP-29.1.1.
// boot_loop2: init formats fatal boot errors before io_lib is available.
fn display(term: Term) -> Result<Term, VmError> {
    display_match_spec(term)?;
    Ok(Term::atom(arinsal_term::atoms::TRUE))
}

/// `erts_dsprintf(dsbufp, "%.*T", precision, term)`: the term printed into a buffer.
// Port of erts/emulator/beam/erl_printf_term.c (erts_printf_term) through erl_printf.c
// (erts_dsprintf), OTP-29.1.1.
pub(crate) fn printf_t(term: Term, precision: i32) -> Vec<u8> {
    let mut out = Vec::new();
    arinsal_term::printf_term::erts_printf_t(&mut out, term, precision);
    out
}

/// `erts_printf("%.*T\n", INT_MAX, term)`: `write_f_add_cr` ends the line with CR LF.
pub(crate) fn display_match_spec(term: Term) -> Result<(), VmError> {
    let mut rendered = printf_t(term, i32::MAX);
    rendered.extend_from_slice(b"\r\n");
    std::io::stdout()
        .lock()
        .write_all(&rendered)
        .map_err(|error| VmError::Unsupported(format!("display write: {error}")))
}

fn term_to_string(process: &mut Process, args: &[Term]) -> Result<Term, VmError> {
    let limit = if atom_name(args[1]) == Some("undefined") {
        i32::MAX
    } else {
        i32::try_from(args[1].as_small().ok_or_else(badarg)?)
            .ok()
            .filter(|limit| *limit > 1 && *limit < i32::MAX)
            .ok_or_else(badarg)?
    };
    let rendered = printf_t(args[0], limit);
    let bytes = rendered
        .iter()
        .map(|byte| Term::small(i64::from(*byte)).unwrap());
    TermBuilder::new(&mut arinsal_bifs::ProcessHeapHandle(&mut process.heap))
        .list_from_iter(bytes)
        .map_err(|error| VmError::Unsupported(format!("term_to_string allocation: {error:?}")))
}

// Port of erts/emulator/beam/bif.c:4192 (display_string_2), OTP-29.1.1.
// boot_loop1: logger_simple_h writes directly to stdout after a boot failure.
fn display_string(args: &[Term]) -> Result<(), ()> {
    use arinsal_etf::OwnedTerm;

    fn append_string(value: &OwnedTerm, bytes: &mut Vec<u8>) -> Result<(), ()> {
        match value {
            OwnedTerm::Nil => Ok(()),
            OwnedTerm::List { elems, tail } => {
                for element in elems {
                    append_string(element, bytes)?;
                }
                append_string(tail, bytes)
            }
            OwnedTerm::Int(codepoint) => {
                let c = u32::try_from(*codepoint)
                    .ok()
                    .and_then(char::from_u32)
                    .ok_or(())?;
                let mut buffer = [0; 4];
                bytes.extend_from_slice(c.encode_utf8(&mut buffer).as_bytes());
                Ok(())
            }
            OwnedTerm::Binary(binary) => {
                bytes.extend_from_slice(binary);
                Ok(())
            }
            _ => Err(()),
        }
    }

    let destination = args[0]
        .as_atom()
        .and_then(|atom| global_atoms().text(atom))
        .ok_or(())?;
    let value = arinsal_term::to_owned(args[1]).map_err(|_| ())?;
    let mut bytes = Vec::new();
    append_string(&value, &mut bytes)?;
    match destination {
        "stdout" => std::io::stdout().lock().write_all(&bytes),
        "stderr" => std::io::stderr().lock().write_all(&bytes),
        _ => return Err(()),
    }
    .map_err(|_| ())
}

/// The `system_info/1` items that need only the calling process, as erts computes them from
/// `c_p` and globals: the light BIF path runs them without leaving the generated code.
/// `None` means the item is not one of them (the scheduler path or the BIF table answers).
// Port of erts/emulator/beam/erl_bif_info.c (system_info_1), OTP-29.1.1.
pub(crate) fn system_info_process_item(
    process: &mut Process,
    name: &str,
) -> Option<Result<Term, VmError>> {
    match Some(name) {
        Some("alloc_util_allocators") => Some(allocator_names(process)),
        Some("allocator") => Some(all_allocator_options(process)),
        // Port of erts/emulator/beam/erl_bif_info.c:2942, OTP-29.1.1.
        Some("process_count") => Some(non_neg(process, process_count(process) as u64)),
        // Port of erts/emulator/beam/erl_bif_info.c:2946, OTP-29.1.1.
        Some("port_count") => Some(non_neg(
            process,
            process
                .runtime
                .as_ref()
                .map_or(0, |runtime| runtime.ports.live_count()) as u64,
        )),
        // Port of erts/emulator/beam/erl_bif_info.c:3521, OTP-29.1.1.
        Some("atom_count") => Some(non_neg(process, global_atoms().len() as u64)),
        // Port of erts/emulator/beam/erl_gc.c:243-291 (erts_init_gc) and :353-381
        // (erts_heap_sizes), OTP-29.1.1.
        Some("heap_sizes") => Some(heap_sizes(process)),
        // Port of erts/emulator/beam/erl_bif_info.c:3518 (atom_limit), OTP-29.1.1.
        Some("atom_limit") => Some(non_neg(process, global_atoms().limit() as u64)),
        // Port of erts/emulator/beam/erl_bif_info.c:3408-3411, OTP-29.1.1.
        Some("scheduling_statistics") => Some(scheduling_statistics_term(process, false)),
        Some("total_scheduling_statistics") => Some(scheduling_statistics_term(process, true)),
        // Port of erts/emulator/beam/erl_bif_info.c:3418 (dist_buf_busy_limit), OTP-29.1.1:
        // `erts_dist_buf_busy_limit` in bytes (+zdbbl, set before the node is alive).
        Some("dist_buf_busy_limit") => {
            let limit = crate::node_tables::lock().distribution_buffer_busy_limit;
            Some(non_neg(process, limit))
        }
        // Port of erts/emulator/beam/erl_bif_info.c:3426 (delayed_node_table_gc) and
        // erl_node_tables.c (erts_delayed_node_table_gc), OTP-29.1.1: the live delay, which
        // `erts_debug:set_internal_state(node_tab_delayed_delete, _)` changes.
        Some("delayed_node_table_gc") => Some(match crate::node_tables::delayed_node_table_gc() {
            crate::node_tables::NODE_TAB_DELAY_GC_INFINITY => {
                Ok(Term::atom(arinsal_term::atoms::INFINITY))
            }
            secs => non_neg(process, secs),
        }),
        // Port of erts/emulator/beam/erl_bif_info.c:3524-3529, OTP-29.1.1.
        Some("tolerant_timeofday") => Some(Ok(Term::atom(arinsal_term::atoms::DISABLED))),
        // Port of erts/emulator/beam/erl_bif_info.c:3515, OTP-29.1.1.
        Some("ets_count") => Some(non_neg(
            process,
            process
                .runtime
                .as_ref()
                .map(|runtime| runtime.ets.read().unwrap().table_count())
                .unwrap_or(0) as u64,
        )),
        // Port of erts/emulator/beam/erl_bif_info.c:3547-3548, OTP-29.1.1.
        Some("system_logger") => Some(Ok(system_logger(process))),
        Some("debug_compiled") => Some(Ok(Term::atom(arinsal_term::atoms::FALSE))),
        // Port of erts/emulator/beam/erl_bif_info.c (system_info_1), OTP-29.1.1.
        Some("port_tasks") => Some(Ok(Term::atom(arinsal_term::atoms::TRUE))),
        Some("io_thread" | "lock_counting") => Some(Ok(Term::atom(arinsal_term::atoms::FALSE))),
        Some("literal_test") => Some(Ok(crate::atom_cache::put("range"))),
        Some("reader_groups_map") => Some(cpu_groups_map_info(process, CpuGroupsKind::Reader)),
        Some("decentralized_counter_groups_map") => Some(cpu_groups_map_info(
            process,
            CpuGroupsKind::DecentralizedCounter,
        )),
        Some("dist_ctrl") => Some(dist_ctrl_info(process)),
        Some("modified_timing_level") => Some(Ok(arinsal_args::active_emulator_flags()
            .ignored
            .iter()
            .find(|flag| flag.name == "+T")
            .and_then(|flag| flag.value.as_deref())
            .and_then(|level| level.parse::<i64>().ok())
            .and_then(Term::small)
            .unwrap_or_else(|| crate::atom_cache::put("undefined")))),
        Some("halt_flush_timeout") => Some(Ok(arinsal_args::active_emulator_flags()
            .ignored
            .iter()
            .find(|flag| flag.name == "+zhft")
            .and_then(|flag| flag.value.as_deref())
            .and_then(|timeout| timeout.parse::<i64>().ok())
            .filter(|timeout| *timeout >= 0)
            .and_then(Term::small)
            .unwrap_or_else(|| crate::atom_cache::put("infinity")))),
        Some("compile_info") => Some(owned_system_info(
            process,
            arinsal_etf::OwnedTerm::List {
                elems: vec![
                    tagged_text(
                        "ldflags",
                        option_env!("CARGO_ENCODED_RUSTFLAGS").unwrap_or(""),
                    ),
                    tagged_text("cflags", std::env::consts::ARCH),
                    tagged_text(
                        "config_h",
                        if cfg!(debug_assertions) {
                            "debug_assertions"
                        } else {
                            "optimized"
                        },
                    ),
                ],
                tail: Box::new(arinsal_etf::OwnedTerm::Nil),
            },
        )),
        Some("embedded_3pps") => Some(owned_system_info(
            process,
            arinsal_etf::OwnedTerm::Map(vec![
                (
                    arinsal_etf::OwnedTerm::Atom("included".into()),
                    owned_atom_list(&["ryu", "zstd", "zlib"]),
                ),
                (
                    arinsal_etf::OwnedTerm::Atom("excluded".into()),
                    owned_atom_list(&["asmjit", "pcre2", "STL"]),
                ),
            ]),
        )),
        Some("emu_args") => Some(owned_system_info(
            process,
            owned_list(
                arinsal_args::active_emu_args()
                    .iter()
                    .map(|value| owned_text(value))
                    .collect::<Vec<_>>(),
            ),
        )),
        Some("thread_progress") => {
            arinsal_sched::thread_progress_debug_print_state();
            Some(Ok(Term::atom(arinsal_term::atoms::TRUE)))
        }
        Some("update_cpu_info") => Some(Ok(crate::atom_cache::put(
            if arinsal_alloc::cpuinfo::update_cpu_info() {
                "changed"
            } else {
                "unchanged"
            },
        ))),
        // Port of erts/emulator/beam/erl_bif_info.c:3448-3449, OTP-29.1.1.
        // Arinsal's loaded BEAM select instructions use the jump-table dispatch path.
        Some("beam_jump_table") => Some(Ok(Term::atom(arinsal_term::atoms::TRUE))),
        // Port of erts/emulator/beam/erl_bif_info.c:3370-3376, OTP-29.1.1.
        Some("lock_checking") => Some(Ok(Term::atom(arinsal_term::atoms::FALSE))),
        // Port of erts/emulator/beam/erl_bif_info.c:2888-2889, OTP-29.1.1.
        Some("ets_always_compress") => Some(Ok(Term::atom(arinsal_term::atoms::FALSE))),
        // Port of erts/emulator/beam/erl_bif_info.c:3412 (taints), OTP-29.1.1.
        Some("taints") => Some(crate::ddll::taint_term(process)),
        // Port of erts/emulator/beam/erl_bif_info.c:3235-3248 (driver_version, nif_version), OTP-29.1.1.
        Some("driver_version") => Some(crate::ddll::text_term(
            process,
            &format!(
                "{}.{}",
                arinsal_drv::layout::ERL_DRV_EXTENDED_MAJOR_VERSION,
                arinsal_drv::layout::ERL_DRV_EXTENDED_MINOR_VERSION
            ),
        )),
        Some("nif_version") => Some(crate::ddll::text_term(process, "2.18")),
        Some("threads") => Some(Ok(Term::atom(arinsal_term::atoms::TRUE))),
        Some("check_io") => Some(check_io_info(process)),
        // Port of erts/emulator/beam/erl_bif_info.c:3222 (system_info_1 cpu_quota), OTP-29.1.1.
        Some("cpu_quota") => {
            let quota = arinsal_alloc::cpuinfo::cpu_info().quota;
            Some(if quota > 0 {
                non_neg(process, quota as u64)
            } else {
                Ok(crate::atom_cache::put("unknown"))
            })
        }
        Some("ethread_info") => Some(ethread_info(process)),
        // Port of erts/emulator/beam/erl_bif_info.c (system_info_1) and
        // erts/lib_src/common/ethr_aux.c (ethr_no_used_tse), OTP-29.1.1. Arinsal does not
        // allocate ETHR thread-specific event objects, so its used-event count is zero.
        Some("ethread_used_tse") => Some(non_neg(process, 0)),
        // Port of erts/emulator/beam/erl_bif_info.c:3549 (max_integer), OTP-29.1.1.
        Some("max_integer") => Some(max_integer(process)),
        // Port of erts/emulator/beam/erl_bif_info.c:3179 (system_info_1), OTP-29.1.1.
        Some("creation") => Some(non_neg(
            process,
            u64::from(crate::node_tables::this_node().1),
        )),
        // Port of erts/emulator/beam/erl_bif_info.c:2773 (system_info_1), OTP-29.1.1.
        Some("schedulers_online") => Some(read_flags(process, |process, flags| {
            non_neg(process, flags.schedulers_online as u64)
        })),
        Some("schedulers" | "schedulers_total") => Some(read_flags(process, |process, flags| {
            non_neg(process, flags.schedulers_total as u64)
        })),
        // Port of erts/emulator/beam/erl_bif_info.c:3258-3335 (schedulers_state, schedulers_active),
        // OTP-29.1.1.
        Some("schedulers_active") => {
            Some(non_neg(process, normal_schedulers_active(process) as u64))
        }
        Some("schedulers_state") => {
            let (total, online) = with_flags(process, |flags| {
                (
                    flags.schedulers_total as i64,
                    flags.schedulers_online as i64,
                )
            });
            let active = normal_schedulers_active(process) as i64;
            Some(owned_system_info(
                process,
                arinsal_etf::OwnedTerm::Tuple(vec![
                    arinsal_etf::OwnedTerm::Int(total),
                    arinsal_etf::OwnedTerm::Int(online),
                    arinsal_etf::OwnedTerm::Int(active),
                ]),
            ))
        }
        // Port of erts/emulator/beam/erl_bif_info.c:3338 (run_queues = erts_no_run_queues), OTP-29.1.1:
        // one run queue per scheduler.
        Some("run_queues") => Some(read_flags(process, |process, flags| {
            non_neg(process, flags.schedulers_total as u64)
        })),
        // Port of erts/emulator/beam/erl_bif_info.c:3283-3324 (`all_schedulers_state`), OTP-29.1.1.
        Some("all_schedulers_state") => Some(all_schedulers_state(process)),
        Some("dirty_cpu_schedulers") => Some(read_flags(process, |process, flags| {
            non_neg(process, flags.dirty_cpu_total as u64)
        })),
        Some("dirty_cpu_schedulers_online") => Some(non_neg(
            process,
            dirty_cpu_schedulers_online(process) as u64,
        )),
        Some("dirty_io_schedulers") => Some(read_flags(process, |process, flags| {
            non_neg(process, flags.dirty_io_total as u64)
        })),
        // Port of erts/emulator/beam/erl_bif_info.c:3032-3037 (thread_pool_size), OTP-29.1.1.
        Some("thread_pool_size") => Some(read_flags(process, |process, flags| {
            non_neg(process, flags.thread_pool_size as u64)
        })),
        // Port of erts/emulator/beam/erl_bif_info.c (system_info_1 garbage_collection), OTP-29.1.1:
        // the four tuples in the order erts conses them.
        Some("garbage_collection") => Some((|| {
            let defaults = gc_defaults(process.runtime);
            let max_heap =
                Term::small(i64::try_from(defaults.max_heap().size).map_err(|_| badarg())?)
                    .ok_or_else(badarg)?;
            let max_heap = tuple(
                process,
                &[Term::atom(arinsal_term::atoms::MAX_HEAP_SIZE), max_heap],
            )?;
            let bin_vheap = tagged(
                process,
                "min_bin_vheap_size",
                defaults.min_bin_vheap_size() as u64,
            )?;
            let heap = tagged(process, "min_heap_size", defaults.min_heap_size() as u64)?;
            let sweep = tagged(
                process,
                "fullsweep_after",
                u64::from(defaults.max_gen_gcs()),
            )?;
            cons_list(process, &[max_heap, bin_vheap, heap, sweep])
        })()),
        Some("fullsweep_after") => {
            let value = gc_defaults(process.runtime).max_gen_gcs();
            Some(tagged(process, "fullsweep_after", u64::from(value)))
        }
        // Port of erts/emulator/beam/erl_bif_info.c:2884-2885, OTP-29.1.1.
        Some("trace_control_word") => {
            Some(Term::small(trace_control_word_value(process)).ok_or_else(badarg))
        }
        Some("min_heap_size") => {
            let value = gc_defaults(process.runtime).min_heap_size();
            Some(tagged(process, "min_heap_size", value as u64))
        }
        Some("min_bin_vheap_size") => {
            let value = gc_defaults(process.runtime).min_bin_vheap_size();
            Some(tagged(process, "min_bin_vheap_size", value as u64))
        }
        Some("max_heap_size") => {
            let value = gc_defaults(process.runtime).max_heap();
            Some(max_heap_map(process, value))
        }
        Some("multi_scheduling") => {
            Some(Ok(crate::atom_cache::put(multi_scheduling_state(process))))
        }
        // Port of erts/emulator/beam/erl_bif_info.c:3390 (multi_scheduling_blockers), OTP-29.1.1.
        Some(name @ ("multi_scheduling_blockers" | "normal_multi_scheduling_blockers")) => {
            let normal = name.starts_with("normal");
            Some(multi_scheduling_blockers(process, normal))
        }
        // Port of erts/emulator/beam/erl_bif_info.c:3251 and
        // erts/emulator/beam/erl_cpu_topology.c:662-692, OTP-29.1.1.
        Some("scheduler_bind_type") => {
            let bind_type = runtime_state(process)
                .cpu_bind_order
                .lock()
                .expect("CPU bind order")
                .clone()
                .or_else(|| arinsal_args::active_scheduler_options().0.bind_type)
                .unwrap_or_else(|| "u".to_owned());
            let atom_name = match bind_type.as_str() {
                "default_bind" => "thread_no_node_processor_spread",
                "spread" | "s" => "spread",
                "processor_spread" | "ps" => "processor_spread",
                "thread_spread" | "ts" => "thread_spread",
                "thread_no_node_processor_spread" | "tnnps" => "thread_no_node_processor_spread",
                "no_node_processor_spread" | "nnps" => "no_node_processor_spread",
                "no_node_thread_spread" | "nnts" => "no_node_thread_spread",
                "no_spread" | "ns" => "no_spread",
                _ => "unbound",
            };
            Some(Ok(crate::atom_cache::put(atom_name)))
        }
        Some("scheduler_bindings") => Some(read_flags(process, |process, flags| {
            let bindings = process
                .runtime
                .as_ref()
                .and_then(|runtime| runtime.scheduler().ok())
                .map(|scheduler| scheduler.cpu_bindings())
                .unwrap_or_else(|| vec![None; flags.schedulers_total]);
            let values = bindings
                .into_iter()
                .map(|cpu| {
                    cpu.map_or_else(
                        || crate::atom_cache::put("unbound"),
                        |cpu| small(cpu as i64),
                    )
                })
                .collect::<Vec<_>>();
            tuple(process, &values)
        })),
        // Port of erts/emulator/beam/erl_bif_info.c:3352-3353, OTP-29.1.1.
        Some("port_parallelism") => Some(Ok(Term::atom(
            if arinsal_args::active_scheduler_options()
                .0
                .port_parallelism
                .unwrap_or(false)
            {
                arinsal_term::atoms::TRUE
            } else {
                arinsal_term::atoms::FALSE
            },
        ))),
        Some("sequential_tracer") => Some(crate::seq_trace::system_tracer_info(process)),
        _ => None,
    }
}

fn heap_sizes(process: &mut Process) -> Result<Term, VmError> {
    use arinsal_etf::OwnedTerm as O;

    let capacity = if usize::BITS == 64 { 154 } else { 59 };
    let max_size = if usize::BITS == 64 {
        1_u64 << 50
    } else {
        u64::from(u32::MAX) / 4
    };
    let mut sizes = Vec::with_capacity(capacity);
    sizes.extend([12_u64, 38]);
    for index in 2..23 {
        sizes.push(sizes[index - 1] + sizes[index - 2] + 1);
    }
    for _ in 23..capacity {
        let previous = *sizes.last().expect("the initial heap sizes are nonempty");
        let next = previous + previous / 5;
        if next > max_size {
            // erts decrements its loop index before publishing num_heap_sizes, which drops
            // the last valid entry as well as the first entry that exceeds max_size.
            sizes.pop();
            break;
        }
        sizes.push(next);
    }
    let values = sizes
        .into_iter()
        .map(|size| O::Int(i64::try_from(size).expect("heap size fits a signed word")))
        .collect();
    owned_system_info(
        process,
        O::List {
            elems: values,
            tail: Box::new(O::Nil),
        },
    )
}

fn allocator_names(process: &mut Process) -> Result<Term, VmError> {
    use arinsal_etf::OwnedTerm as O;
    // Port of erl_alloc.c:2805. Names are interned from the highest allocator down.
    alloc_atoms::note_alloc_util_allocator_names();
    let names = [
        "temp_alloc",
        "sl_alloc",
        "std_alloc",
        "ll_alloc",
        "eheap_alloc",
        "ets_alloc",
        "fix_alloc",
        "literal_alloc",
        "binary_alloc",
        "driver_alloc",
    ];
    owned_system_info(
        process,
        O::List {
            elems: names.into_iter().map(|name| O::Atom(name.into())).collect(),
            tail: Box::new(O::Nil),
        },
    )
}

// Port of erts/emulator/beam/erl_bif_info.c:2943 (system_info process_count), OTP-29.1.1.
fn process_count(process: &Process) -> usize {
    process
        .runtime
        .as_ref()
        .and_then(|runtime| runtime.scheduler_if_started())
        .map_or(1, |scheduler| scheduler.process_count())
}

pub(crate) fn system_info_dump(process: &mut Process, selector: &str) -> Result<Term, VmError> {
    use arinsal_etf::OwnedTerm as O;

    let dump = match selector {
        "info" => format!("Arinsal emulator\nProcesses: {}\n", process_count(process)),
        "procs" => {
            let Some(runtime) = process.runtime.as_ref() else {
                return owned_system_info(process, O::Binary(Vec::new()));
            };
            let pids = runtime.process_pids();
            let mut dump = String::new();
            for pid in pids {
                use std::fmt::Write as _;
                let _ = writeln!(dump, "{pid:?}");
            }
            dump
        }
        "loaded" => {
            let mut dump = String::new();
            if let Some(runtime) = process.runtime {
                runtime.with_active_code(|_, tables| {
                    for module in tables.modules.iter() {
                        use std::fmt::Write as _;
                        let _ = writeln!(dump, "{}", module.name);
                    }
                });
            }
            dump
        }
        "dist" => {
            let tables = crate::node_tables::lock();
            let mut dump = String::new();
            for entry in tables
                .entries
                .values()
                .map(|dep| dep.lock())
                .filter(|entry| entry.connected)
            {
                use std::fmt::Write as _;
                let _ = writeln!(dump, "{} ({})", entry.name, entry.connection_id);
            }
            dump
        }
        _ => unreachable!("system_info_dump only handles info and procs"),
    };
    owned_system_info(process, O::Binary(dump.into_bytes()))
}

pub(crate) fn system_logger(process: &Process) -> Term {
    system_logger_in(runtime_state(process), process.runtime)
}

/// `erts_set_system_logger(am_logger)` of the dispatcher after a bad logger pid.
pub(crate) fn reset_system_logger(runtime: &crate::process::Runtime) {
    *runtime
        .statistics
        .system_logger
        .lock()
        .expect("system logger") = Term::atom(arinsal_term::atoms::LOGGER);
}

/// `erts_get_system_logger` of `runtime`.
pub(crate) fn runtime_system_logger(runtime: &crate::process::Runtime) -> Term {
    system_logger_in(&runtime.statistics, Some(runtime))
}

// Port of erts/emulator/beam/erl_trace.c (`erts_get_system_logger`; the dispatcher resets a
// dead logger pid to `logger`), OTP-29.1.1.
fn system_logger_in(state: &StatisticsState, runtime: Option<&crate::process::Runtime>) -> Term {
    let mut current = state.system_logger.lock().expect("system logger");
    if let Some(pid) = arinsal_sched::Pid::from_term(*current)
        && runtime
            .and_then(|runtime| runtime.scheduler().ok())
            .is_some_and(|scheduler| !scheduler.lookup(pid))
    {
        *current = Term::atom(arinsal_term::atoms::LOGGER);
    }
    *current
}

// Port of erts/emulator/beam/erl_alloc.c:1708-1840 (handle_args), OTP-29.1.1.
fn allocator_global_settings(
    flags: &[arinsal_args::IgnoredFlag],
) -> (i64, i64, i64, i64, &'static str, i64, u64, bool) {
    let (mut amcbf, mut rmcbf, mut mcs, mut mmap_scs) = (4 * 1024 * 1024, 20, 10, 0);
    let (mut lock_memory, mut ycs, mut mmc, mut sac) = ("no", 1024 * 1024, u64::MAX, true);
    for flag in flags {
        let Some(value) = flag.value.as_deref() else {
            continue;
        };
        let Some(amount) = parse_flag_integer(value) else {
            match flag.name.as_str() {
                "+Mlpm" => lock_memory = if value == "all" { "all" } else { "no" },
                "+Musac" => sac = value == "true",
                _ => {}
            }
            continue;
        };
        match flag.name.as_str() {
            "+MMamcbf" => amcbf = amount.saturating_mul(1024).min(i64::MAX as u64) as i64,
            "+MMrmcbf" => rmcbf = amount.min(i64::MAX as u64) as i64,
            "+MMmcs" => mcs = amount.min(i64::MAX as u64) as i64,
            "+MMscs" => mmap_scs = amount.saturating_mul(1024 * 1024).min(i64::MAX as u64) as i64,
            "+Muycs" => ycs = amount.saturating_mul(1024).min(i64::MAX as u64) as i64,
            "+Mummc" => mmc = amount,
            _ => {}
        }
    }
    (amcbf, rmcbf, mcs, mmap_scs, lock_memory, ycs, mmc, sac)
}

pub(crate) fn allocator_system_info(process: &mut Process, name: &str) -> Result<Term, VmError> {
    use arinsal_etf::OwnedTerm as O;
    let configured = arinsal_args::active_allocator_options();
    if name == "sys_alloc" {
        alloc_atoms::note_sys_alloc_options();
        return owned_system_info(
            process,
            O::List {
                elems: vec![O::Tuple(vec![
                    O::Atom("instance".into()),
                    O::Int(0),
                    O::List {
                        elems: vec![O::Tuple(vec![
                            O::Atom("options".into()),
                            O::List {
                                elems: sys_alloc_option_terms(),
                                tail: Box::new(O::Nil),
                            },
                        ])],
                        tail: Box::new(O::Nil),
                    },
                ])],
                tail: Box::new(O::Nil),
            },
        );
    }
    if name == "mseg_alloc" {
        alloc_atoms::note_mseg();
        let schedulers = configured
            .schedulers
            .and_then(|count| usize::try_from(count).ok())
            .filter(|count| *count > 0)
            .unwrap_or_else(|| arinsal_alloc::cpuinfo::default_schedulers().0);
        let (amcbf, rmcbf, mcs, _, _, _, _, _) = allocator_global_settings(&configured.flags);
        let count = schedulers + 1;
        let instances = (0..count)
            .map(|index| {
                O::Tuple(vec![
                    O::Atom("instance".into()),
                    O::Int(index as i64),
                    O::List {
                        elems: vec![
                            O::Tuple(vec![
                                O::Atom("version".into()),
                                O::List {
                                    elems: "0.9"
                                        .bytes()
                                        .map(|byte| O::Int(i64::from(byte)))
                                        .collect(),
                                    tail: Box::new(O::Nil),
                                },
                            ]),
                            option(
                                "options",
                                O::List {
                                    elems: vec![
                                        option("amcbf", O::Int(amcbf)),
                                        option("rmcbf", O::Int(rmcbf)),
                                        option("mcs", O::Int(mcs)),
                                    ],
                                    tail: Box::new(O::Nil),
                                },
                            ),
                        ],
                        tail: Box::new(O::Nil),
                    },
                ])
            })
            .collect();
        return owned_system_info(
            process,
            O::List {
                elems: instances,
                tail: Box::new(O::Nil),
            },
        );
    }

    let schedulers = configured
        .schedulers
        .and_then(|count| usize::try_from(count).ok())
        .filter(|count| *count > 0)
        .unwrap_or_else(|| arinsal_alloc::cpuinfo::default_schedulers().0);
    let dirty = configured.dirty_instances.unwrap_or(0);
    let Some(mut spec) = default_allocator(name, schedulers) else {
        return Err(badarg());
    };
    apply_allocator_overrides(&mut spec, name, &configured.flags, schedulers);
    if let Some(sbct) = DYN_SBCT
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(name)
    {
        spec.sbct = *sbct;
    }
    if !spec.enabled {
        alloc_atoms::note_disabled_allocator(name);
        return owned_system_info(process, O::Atom("false".into()));
    }
    alloc_atoms::note_one_allocator(name);
    let count = if spec.thread_specific {
        schedulers + dirty + 1
    } else {
        1
    };
    let instances = (0..count)
        .map(|index| {
            let global = index == 0;
            let mut entries = Vec::new();
            entries.push(O::Tuple(vec![
                O::Atom("versions".into()),
                O::List {
                    elems: (if (name == "temp_alloc" && global) || spec.shared_profile {
                        "2.1"
                    } else {
                        "0.9"
                    })
                    .bytes()
                    .map(|byte| O::Int(i64::from(byte)))
                    .collect(),
                    tail: Box::new(O::Nil),
                },
                O::List {
                    elems: "3.0".bytes().map(|byte| O::Int(i64::from(byte))).collect(),
                    tail: Box::new(O::Nil),
                },
            ]));
            entries.push(option("options", allocator_options(&spec, global)));
            if let Some(info) = arinsal_alloc::typed::allocator_info(name, index) {
                entries.push(option("mbcs", allocator_class_info(name, &info.mbcs)));
                entries.push(option("sbcs", allocator_class_info(name, &info.sbcs)));
                entries.push(option(
                    "calls",
                    allocator_calls_info(name, &info.call_counts),
                ));
            }
            O::Tuple(vec![
                O::Atom("instance".into()),
                O::Int(index as i64),
                O::List {
                    elems: entries,
                    tail: Box::new(O::Nil),
                },
            ])
        })
        .collect();
    owned_system_info(
        process,
        O::List {
            elems: instances,
            tail: Box::new(O::Nil),
        },
    )
}

/// Builds one carrier-class section returned by `erts_alcu_info`.
// Port of erts/emulator/beam/erl_alloc_util.c (info_carriers), OTP-29.1.1.
fn allocator_class_info(
    allocator: &str,
    class: &arinsal_alloc::alloc_util::AllocatorClassInfo,
) -> arinsal_etf::OwnedTerm {
    use arinsal_etf::OwnedTerm as O;

    let blocks = if class.blocks_max_ever == 0 {
        O::List {
            elems: Vec::new(),
            tail: Box::new(O::Nil),
        }
    } else {
        let entry = |key: &str, now: usize, max: usize, ever: usize| {
            O::Tuple(vec![
                O::Atom(key.into()),
                O::Int(now as i64),
                O::Int(max as i64),
                O::Int(ever as i64),
            ])
        };
        O::List {
            elems: vec![O::Tuple(vec![
                O::Atom(allocator.into()),
                O::List {
                    elems: vec![
                        entry(
                            "count",
                            class.blocks,
                            class.blocks_max,
                            class.blocks_max_ever,
                        ),
                        entry(
                            "size",
                            class.blocks_size,
                            class.blocks_size_max,
                            class.blocks_size_max_ever,
                        ),
                    ],
                    tail: Box::new(O::Nil),
                },
            ])],
            tail: Box::new(O::Nil),
        }
    };
    let scalar =
        |key: &str, value: usize| O::Tuple(vec![O::Atom(key.into()), O::Int(value as i64)]);
    let series = |key: &str, now: usize, max: usize, ever: usize| {
        O::Tuple(vec![
            O::Atom(key.into()),
            O::Int(now as i64),
            O::Int(max as i64),
            O::Int(ever as i64),
        ])
    };
    O::List {
        elems: vec![
            O::Tuple(vec![O::Atom("blocks".into()), blocks]),
            series(
                "carriers",
                class.carriers,
                class.carriers_max,
                class.carriers_max_ever,
            ),
            scalar("mseg_alloc_carriers", class.mseg_alloc_carriers),
            scalar("sys_alloc_carriers", class.sys_alloc_carriers),
            series(
                "carriers_size",
                class.carriers_size,
                class.carriers_size_max,
                class.carriers_size_max_ever,
            ),
            scalar("mseg_alloc_carriers_size", class.mseg_alloc_carriers_size),
            scalar("sys_alloc_carriers_size", class.sys_alloc_carriers_size),
        ],
        tail: Box::new(O::Nil),
    }
}

/// Builds the allocator call counters returned by `erts_alcu_info`.
// Port of erts/emulator/beam/erl_alloc_util.c (info_calls), OTP-29.1.1.
fn allocator_calls_info(
    allocator: &str,
    calls: &arinsal_alloc::alloc_util::AllocatorCallCounts,
) -> arinsal_etf::OwnedTerm {
    use arinsal_etf::OwnedTerm as O;

    let prefix = allocator.strip_suffix("alloc").unwrap_or(allocator);
    let entries = [
        (format!("{prefix}alloc"), calls.alloc),
        (format!("{prefix}free"), calls.free),
        (format!("{prefix}realloc"), calls.realloc),
        ("mseg_alloc".into(), calls.mseg_alloc),
        ("mseg_dealloc".into(), calls.mseg_dealloc),
        ("mseg_realloc".into(), calls.mseg_realloc),
        ("sys_alloc".into(), calls.sys_alloc),
        ("sys_free".into(), calls.sys_free),
        ("sys_realloc".into(), calls.sys_realloc),
    ];
    O::List {
        elems: entries
            .into_iter()
            .map(|(name, count)| {
                O::Tuple(vec![
                    O::Atom(name),
                    O::Int(count.giga as i64),
                    O::Int(i64::from(count.count)),
                ])
            })
            .collect(),
        tail: Box::new(O::Nil),
    }
}

fn all_allocator_options(process: &mut Process) -> Result<Term, VmError> {
    use arinsal_etf::OwnedTerm as O;
    // Port of erl_alloc.c:2902 (erts_allocator_options).
    alloc_atoms::note_allocator_catalog();
    let active = arinsal_args::active_allocator_options();
    let (amcbf, rmcbf, mcs, mmap_scs, lock_memory, ycs, mmc, sac) =
        allocator_global_settings(&active.flags);
    let schedulers = active
        .schedulers
        .and_then(|count| usize::try_from(count).ok())
        .filter(|count| *count > 0)
        .unwrap_or_else(|| arinsal_alloc::cpuinfo::default_schedulers().0);
    let names = [
        "sys_alloc",
        "temp_alloc",
        "sl_alloc",
        "std_alloc",
        "ll_alloc",
        "eheap_alloc",
        "ets_alloc",
        "fix_alloc",
        "literal_alloc",
        "binary_alloc",
        "driver_alloc",
        "mseg_alloc",
        "sys_aligned_alloc",
        "literal_mmap",
    ];
    let allocators = O::List {
        elems: names.into_iter().map(|name| O::Atom(name.into())).collect(),
        tail: Box::new(O::Nil),
    };
    let mut configured = vec![O::Tuple(vec![
        O::Atom("sys_alloc".into()),
        O::List {
            elems: sys_alloc_option_terms(),
            tail: Box::new(O::Nil),
        },
    ])];
    for name in [
        "temp_alloc",
        "sl_alloc",
        "std_alloc",
        "ll_alloc",
        "eheap_alloc",
        "ets_alloc",
        "fix_alloc",
        "literal_alloc",
        "binary_alloc",
        "driver_alloc",
    ] {
        let Some(mut spec) = default_allocator(name, schedulers) else {
            continue;
        };
        apply_allocator_overrides(&mut spec, name, &active.flags, schedulers);
        configured.push(O::Tuple(vec![
            O::Atom(name.into()),
            allocator_options(&spec, true),
        ]));
    }
    let mut test = default_allocator("test_alloc", schedulers).unwrap();
    apply_allocator_overrides(&mut test, "test_alloc", &active.flags, schedulers);
    configured.push(O::Tuple(vec![
        O::Atom("test_alloc".into()),
        if test.enabled {
            allocator_options(&test, true)
        } else {
            O::List {
                elems: vec![option("e", O::Atom("false".into()))],
                tail: Box::new(O::Nil),
            }
        },
    ]));
    configured.push(O::Tuple(vec![
        O::Atom("mseg_alloc".into()),
        O::List {
            elems: vec![
                option("amcbf", O::Int(amcbf)),
                option("rmcbf", O::Int(rmcbf)),
                option("mcs", O::Int(mcs)),
            ],
            tail: Box::new(O::Nil),
        },
    ]));
    configured.push(O::Tuple(vec![
        O::Atom("alloc_util".into()),
        O::List {
            elems: vec![
                option(
                    "mmc",
                    if mmc <= i64::MAX as u64 {
                        O::Int(mmc as i64)
                    } else {
                        O::BigInt(num_bigint::BigInt::from(mmc))
                    },
                ),
                option("ycs", O::Int(ycs)),
                option("sac", O::Atom(if sac { "true" } else { "false" }.into())),
            ],
            tail: Box::new(O::Nil),
        },
    ]));
    configured.push(O::Tuple(vec![
        O::Atom("erts_mmap".into()),
        O::List {
            elems: vec![option("scs", O::Int(mmap_scs))],
            tail: Box::new(O::Nil),
        },
    ]));
    configured.push(O::Tuple(vec![
        O::Atom("lock_physical_memory".into()),
        O::Atom(lock_memory.into()),
    ]));
    let (malloc, malloc_version) = allocator_malloc_ident();
    owned_system_info(
        process,
        O::Tuple(vec![
            malloc,
            malloc_version,
            allocators,
            O::List {
                elems: configured,
                tail: Box::new(O::Nil),
            },
        ]),
    )
}

/// `{e,true},{m,libc}` plus `tt`/`tp` when `sys_alloc_opt` stored them (`>= 0`).
// Port of erts/emulator/beam/erl_alloc.c:2947-2972 (erts_allocator_options sys_alloc), OTP-29.1.1.
fn sys_alloc_option_terms() -> Vec<arinsal_etf::OwnedTerm> {
    use arinsal_etf::OwnedTerm as O;
    let mut elems = vec![
        option("e", O::Atom("true".into())),
        option("m", O::Atom("libc".into())),
    ];
    let stat = arinsal_alloc::sys_alloc_stat();
    if stat.trim_threshold >= 0 {
        elems.push(option("tt", O::Int(i64::from(stat.trim_threshold))));
    }
    if stat.top_pad >= 0 {
        elems.push(option("tp", O::Int(i64::from(stat.top_pad))));
    }
    elems
}

/// First two elements of `erts_allocator_options`: `{glibc, [major, minor]}` when the C
/// headers define `__GLIBC__`, otherwise `{undefined, []}`.
// Port of erts/emulator/beam/erl_alloc.c:3029-3054, OTP-29.1.1.
fn allocator_malloc_ident() -> (arinsal_etf::OwnedTerm, arinsal_etf::OwnedTerm) {
    use arinsal_etf::OwnedTerm as O;
    match (
        option_env!("ARINSAL_GLIBC_MAJOR"),
        option_env!("ARINSAL_GLIBC_MINOR"),
    ) {
        (Some(major), Some(minor)) => (
            O::Atom("glibc".into()),
            O::List {
                elems: vec![
                    O::Int(major.parse().expect("glibc major")),
                    O::Int(minor.parse().expect("glibc minor")),
                ],
                tail: Box::new(O::Nil),
            },
        ),
        _ => (O::Atom("undefined".into()), O::Nil),
    }
}

#[derive(Clone, Copy)]
struct AllocatorSystemInfo {
    enabled: bool,
    thread_specific: bool,
    scheduler_divisor: u64,
    shared_profile: bool,
    base_mmbcs: u64,
    base_lmbcs: u64,
    base_smbcs: u64,
    mmbcs_explicit: bool,
    lmbcs_explicit: bool,
    smbcs_explicit: bool,
    atags: u64,
    ramv: bool,
    strategy: &'static str,
    global_strategy: &'static str,
    sbct: u64,
    asbcst: u64,
    rsbcst: u64,
    rsbcmt: u64,
    rmbcmt: u64,
    mmbcs: u64,
    mmmbc: u64,
    mmsbc: u64,
    lmbcs: u64,
    smbcs: u64,
    acul: u64,
    acful: u64,
    acnl: u64,
    acfml: u64,
    mbcgs: u64,
    mbsd: Option<u64>,
    cp: &'static str,
}

// Port of erts/emulator/beam/erl_alloc.c:221-425 (default allocator initializers), OTP-29.1.1.
fn default_allocator(name: &str, schedulers: usize) -> Option<AllocatorSystemInfo> {
    let mbc = (128 * 1024 / schedulers.clamp(1, 4)) as u64;
    let lbc = 5 * 1024 * 1024;
    let sbc = (1024 * 1024 / schedulers.clamp(1, 4)) as u64;
    let mut value = AllocatorSystemInfo {
        enabled: true,
        thread_specific: true,
        scheduler_divisor: schedulers.clamp(1, 4) as u64,
        shared_profile: false,
        base_mmbcs: 0,
        base_lmbcs: 0,
        base_smbcs: 0,
        mmbcs_explicit: false,
        lmbcs_explicit: false,
        smbcs_explicit: false,
        atags: 0,
        ramv: false,
        strategy: "aoffcbf",
        global_strategy: "aoffcbf",
        sbct: 512 * 1024,
        asbcst: 4_145_152,
        rsbcst: 20,
        rsbcmt: 80,
        rmbcmt: 50,
        mmbcs: mbc,
        mmmbc: u64::MAX,
        mmsbc: 256,
        lmbcs: lbc,
        smbcs: sbc,
        acul: 60,
        acful: 0,
        acnl: 1000,
        acfml: 0,
        mbcgs: 10,
        mbsd: None,
        cp: "undefined",
    };
    match name {
        "temp_alloc" => {
            value.strategy = "af";
            value.global_strategy = "gf";
            value.rsbcst = 90;
            value.rmbcmt = 100;
            value.mmbcs = 128 * 1024;
            value.lmbcs = 10 * 1024 * 1024;
            value.smbcs = 1024 * 1024;
            value.acul = 0;
            value.acnl = 0;
            value.mbsd = Some(3);
        }
        "sl_alloc" => {
            value.rsbcst = 80;
            value.rmbcmt = 50;
            value.cp = "S";
        }
        "std_alloc" => {
            value.rsbcst = 20;
            value.cp = "D";
        }
        "ets_alloc" => {
            value.rsbcst = 20;
            value.cp = "E";
        }
        "fix_alloc" => {
            value.rsbcst = 20;
            value.cp = "F";
        }
        "ll_alloc" => {
            value.sbct = u64::MAX;
            value.asbcst = 0;
            value.rsbcst = 0;
            value.rsbcmt = 0;
            value.rmbcmt = 0;
            value.mmbcs = 2 * 1024 * 1024 / schedulers.clamp(1, 4) as u64;
            value.mmsbc = 0;
            value.acul = 85;
            value.cp = "L";
        }
        "eheap_alloc" => {
            value.rsbcst = 50;
            value.mmbcs = 512 * 1024 / schedulers.clamp(1, 4) as u64;
            value.acul = 45;
            value.cp = "H";
        }
        "literal_alloc" => {
            value.thread_specific = false;
            value.strategy = "aobf";
            value.global_strategy = "aobf";
            value.sbct = u64::MAX;
            value.asbcst = 0;
            value.rsbcst = 0;
            value.rsbcmt = 0;
            value.rmbcmt = 0;
            value.mmbcs = 1024 * 1024;
            value.mmsbc = 0;
            value.lmbcs = 10 * 1024 * 1024;
            value.smbcs = 1024 * 1024;
            value.acul = 0;
            value.acnl = 0;
        }
        "binary_alloc" | "driver_alloc" => {
            value.atags = 1;
            value.rsbcst = 20;
            value.rmbcmt = 50;
            value.cp = if name == "binary_alloc" { "B" } else { "R" };
        }
        "test_alloc" => {
            value.enabled = false;
            value.atags = 1;
            value.strategy = "aoffcbf";
            value.global_strategy = "aoffcbf";
            value.sbct = 16 * 1024;
            value.mmbcs = 0;
            value.lmbcs = 8 * 1024;
            value.smbcs = 4 * 1024;
            value.rsbcst = 20;
            value.rsbcmt = 80;
            value.rmbcmt = 50;
            value.acul = 60;
            value.acnl = 1000;
            value.cp = "Z";
        }
        _ => return None,
    }
    value.base_mmbcs = value.mmbcs;
    value.base_lmbcs = value.lmbcs;
    value.base_smbcs = value.smbcs;
    Some(value)
}

// Port of erts/emulator/beam/erl_alloc.c:1283-1554 (handle_au_arg), OTP-29.1.1.
fn apply_allocator_overrides(
    spec: &mut AllocatorSystemInfo,
    name: &str,
    flags: &[arinsal_args::IgnoredFlag],
    schedulers: usize,
) {
    for flag in flags {
        let Some(value) = flag.value.as_deref() else {
            continue;
        };
        let Some(rest) = flag.name.strip_prefix("+M") else {
            continue;
        };
        if rest == "ea" {
            match value {
                "min" | "max" => {
                    if matches!(
                        name,
                        "binary_alloc"
                            | "std_alloc"
                            | "ets_alloc"
                            | "eheap_alloc"
                            | "ll_alloc"
                            | "driver_alloc"
                            | "fix_alloc"
                            | "sl_alloc"
                    ) {
                        spec.enabled = value == "max";
                    }
                }
                "r9c" | "r10b" | "r11b" => apply_allocator_preset(spec, name, value, schedulers),
                _ => {}
            }
            continue;
        }
        let applies = if rest.starts_with('u') {
            matches!(
                name,
                "binary_alloc"
                    | "std_alloc"
                    | "ets_alloc"
                    | "eheap_alloc"
                    | "ll_alloc"
                    | "driver_alloc"
                    | "fix_alloc"
                    | "sl_alloc"
            )
        } else {
            rest.chars().next().is_some_and(|prefix| match prefix {
                'T' => name == "temp_alloc",
                'S' => name == "sl_alloc",
                'D' => name == "std_alloc",
                'L' => name == "ll_alloc",
                'H' => name == "eheap_alloc",
                'E' => name == "ets_alloc",
                'F' => name == "fix_alloc",
                'I' => name == "literal_alloc",
                'B' => name == "binary_alloc",
                'R' => name == "driver_alloc",
                'Z' => name == "test_alloc",
                _ => false,
            })
        };
        if !applies {
            continue;
        }
        let switch = &rest[1..];
        match switch {
            "e" => spec.enabled = value == "true",
            "t" => {
                let was_thread_specific = spec.thread_specific;
                spec.thread_specific = value == "true";
                if value == "false" && was_thread_specific {
                    spec.acul = 0;
                    spec.acful = 0;
                    spec.acnl = 0;
                    if matches!(
                        name,
                        "sl_alloc"
                            | "std_alloc"
                            | "ll_alloc"
                            | "eheap_alloc"
                            | "ets_alloc"
                            | "fix_alloc"
                            | "binary_alloc"
                            | "driver_alloc"
                    ) {
                        if !spec.mmbcs_explicit {
                            spec.mmbcs = spec.mmbcs.saturating_mul(spec.scheduler_divisor);
                        }
                        if !spec.lmbcs_explicit {
                            spec.lmbcs = 10 * 1024 * 1024;
                        }
                        if !spec.smbcs_explicit {
                            spec.smbcs = 1024 * 1024;
                        }
                        spec.global_strategy = "gf";
                        spec.mbsd = Some(3);
                        spec.shared_profile = true;
                    }
                } else if value == "true" && !was_thread_specific && spec.shared_profile {
                    if !spec.mmbcs_explicit {
                        spec.mmbcs = spec.base_mmbcs;
                    }
                    if !spec.lmbcs_explicit {
                        spec.lmbcs = spec.base_lmbcs;
                    }
                    if !spec.smbcs_explicit {
                        spec.smbcs = spec.base_smbcs;
                    }
                }
            }
            "ramv" => spec.ramv = value == "true",
            "atags" => {
                spec.atags = match value {
                    "true" => 1,
                    "code" => 2,
                    _ => 0,
                }
            }
            "sbct" => {
                if let Some(number) = parse_flag_integer(value) {
                    spec.sbct = number.saturating_mul(1024)
                }
            }
            "asbcst" => {
                if let Some(number) = parse_flag_integer(value) {
                    spec.asbcst = number.saturating_mul(1024)
                }
            }
            "rsbcst" => {
                if let Some(number) = parse_flag_integer(value) {
                    spec.rsbcst = number.min(100)
                }
            }
            "rsbcmt" => {
                if let Some(number) = parse_flag_integer(value) {
                    spec.rsbcmt = number.min(100)
                }
            }
            "rmbcmt" => {
                if let Some(number) = parse_flag_integer(value) {
                    spec.rmbcmt = number.min(100)
                }
            }
            "mmbcs" => {
                if let Some(number) = parse_flag_integer(value) {
                    spec.mmbcs = number.saturating_mul(1024);
                    spec.mmbcs_explicit = true;
                }
            }
            "mmmbc" => {
                if let Some(number) = parse_flag_integer(value) {
                    spec.mmmbc = number
                }
            }
            "mmsbc" => {
                if let Some(number) = parse_flag_integer(value) {
                    spec.mmsbc = number
                }
            }
            "lmbcs" => {
                if let Some(number) = parse_flag_integer(value) {
                    spec.lmbcs = number.saturating_mul(1024);
                    spec.lmbcs_explicit = true;
                }
            }
            "smbcs" => {
                if let Some(number) = parse_flag_integer(value) {
                    spec.smbcs = number.saturating_mul(1024);
                    spec.smbcs_explicit = true;
                }
            }
            "acul" => {
                if let Some(number) = parse_flag_integer(value) {
                    spec.acul = number.min(100)
                } else if value == "de" {
                    spec.acul = match name {
                        "ll_alloc" => 85,
                        "eheap_alloc" => 45,
                        _ => 60,
                    }
                }
            }
            "acful" => {
                if let Some(number) = parse_flag_integer(value) {
                    spec.acful = number.min(100)
                }
            }
            "acnl" => {
                if let Some(number) = parse_flag_integer(value) {
                    spec.acnl = number
                }
            }
            "acfml" => {
                if let Some(number) = parse_flag_integer(value) {
                    spec.acfml = number
                }
            }
            "mbcgs" => {
                if let Some(number) = parse_flag_integer(value) {
                    spec.mbcgs = number
                }
            }
            "mbsd" => {
                if let Some(number) = parse_flag_integer(value) {
                    spec.mbsd = Some(number.max(1))
                }
            }
            "cp" => {
                spec.cp = match value {
                    "B" => "B",
                    "D" => "D",
                    "E" => "E",
                    "F" => "F",
                    "H" => "H",
                    "L" => "L",
                    "R" => "R",
                    "S" => "S",
                    "@" => "@",
                    ":" => ":",
                    _ => spec.cp,
                }
            }
            "as" => {
                let strategy = match value {
                    "bf" => "bf",
                    "aobf" => "aobf",
                    "gf" => "gf",
                    "af" => "af",
                    "aoff" => "aoff",
                    "aoffcbf" => "aoffcbf",
                    "aoffcaobf" => "aoffcaobf",
                    "ageffcaoff" => "ageffcaoff",
                    "ageffcbf" => "ageffcbf",
                    "ageffcaobf" => "ageffcaobf",
                    "chaosff" if name == "test_alloc" => "chaosff",
                    _ => spec.strategy,
                };
                spec.strategy = strategy;
                spec.global_strategy = strategy;
            }
            _ => {}
        }
    }
}

// Port of erts/emulator/beam/erl_alloc.c:1749-1772 (handle_args +Mea), OTP-29.1.1.
fn apply_allocator_preset(
    spec: &mut AllocatorSystemInfo,
    name: &str,
    preset: &str,
    schedulers: usize,
) {
    if !matches!(
        name,
        "binary_alloc"
            | "std_alloc"
            | "ets_alloc"
            | "eheap_alloc"
            | "ll_alloc"
            | "driver_alloc"
            | "fix_alloc"
            | "sl_alloc"
            | "temp_alloc"
    ) {
        return;
    }
    let default_name = if name == "fix_alloc" {
        "driver_alloc"
    } else {
        name
    };
    if let Some(defaults) = default_allocator(default_name, schedulers) {
        *spec = defaults;
    }
    if name != "temp_alloc" {
        spec.thread_specific = false;
        spec.acul = 0;
        spec.acful = 0;
        spec.ramv = false;
        spec.mmbcs = spec.mmbcs.saturating_mul(spec.scheduler_divisor);
        spec.lmbcs = 5 * 1024 * 1024;
        spec.shared_profile = true;
    }
    if name == "driver_alloc"
        || preset == "r9c"
            && matches!(
                name,
                "sl_alloc" | "std_alloc" | "binary_alloc" | "ets_alloc"
            )
    {
        spec.enabled = false;
    }
}

fn parse_flag_integer(value: &str) -> Option<u64> {
    let value = value.trim_start();
    let value = value.strip_prefix('+').unwrap_or(value);
    let digits = value
        .bytes()
        .take_while(u8::is_ascii_digit)
        .collect::<Vec<_>>();
    if digits.is_empty() {
        return None;
    }
    digits.iter().try_fold(0_u64, |number, digit| {
        number.checked_mul(10)?.checked_add(u64::from(digit - b'0'))
    })
}

fn allocator_options(spec: &AllocatorSystemInfo, global: bool) -> arinsal_etf::OwnedTerm {
    use arinsal_etf::OwnedTerm as O;
    let number = |value: u64| {
        if value <= i64::MAX as u64 {
            O::Int(value as i64)
        } else {
            O::BigInt(num_bigint::BigInt::from(value))
        }
    };
    let bool_atom = |value| O::Atom(if value { "true" } else { "false" }.into());
    let cp = if global || !spec.thread_specific || spec.shared_profile || spec.cp == "undefined" {
        "undefined"
    } else {
        spec.cp
    };
    let mut values = vec![
        option("e", bool_atom(spec.enabled)),
        option("t", bool_atom(spec.thread_specific)),
        option(
            "atags",
            if spec.atags > 1 {
                O::Int(spec.atags as i64)
            } else {
                bool_atom(spec.atags == 1)
            },
        ),
        option("ramv", bool_atom(false)),
        option("sbct", number(spec.sbct)),
        option("asbcst", number(spec.asbcst)),
        option("rsbcst", number(spec.rsbcst)),
        option("rsbcmt", number(spec.rsbcmt)),
        option("rmbcmt", number(spec.rmbcmt)),
        option("mmbcs", number(spec.mmbcs)),
        option("mmmbc", number(spec.mmmbc)),
        option("mmsbc", number(spec.mmsbc)),
        option("lmbcs", number(spec.lmbcs)),
        option("smbcs", number(spec.smbcs)),
        option("mbcgs", O::Int(10)),
        option("acful", O::Int(0)),
        option("acul", number(if global { 0 } else { spec.acul })),
        option("acnl", number(if global { 0 } else { spec.acnl })),
        option("acfml", O::Int(0)),
        option("cp", O::Atom(cp.into())),
    ];
    if let Some(mbsd) = spec.mbsd
        && (global || spec.shared_profile)
    {
        values.push(option("mbsd", number(mbsd)));
    }
    values.push(option(
        "as",
        O::Atom(
            if global || spec.shared_profile {
                spec.global_strategy
            } else {
                spec.strategy
            }
            .into(),
        ),
    ));
    O::List {
        elems: values,
        tail: Box::new(O::Nil),
    }
}

fn option(name: &str, value: arinsal_etf::OwnedTerm) -> arinsal_etf::OwnedTerm {
    arinsal_etf::OwnedTerm::Tuple(vec![arinsal_etf::OwnedTerm::Atom(name.into()), value])
}

fn owned_list(elems: Vec<arinsal_etf::OwnedTerm>) -> arinsal_etf::OwnedTerm {
    arinsal_etf::OwnedTerm::List {
        elems,
        tail: Box::new(arinsal_etf::OwnedTerm::Nil),
    }
}

fn owned_atom_list<const N: usize>(atoms: &[&str; N]) -> arinsal_etf::OwnedTerm {
    owned_list(
        atoms
            .iter()
            .map(|atom| arinsal_etf::OwnedTerm::Atom((*atom).into()))
            .collect(),
    )
}

fn owned_text(text: &str) -> arinsal_etf::OwnedTerm {
    owned_list(
        text.chars()
            .map(|ch| arinsal_etf::OwnedTerm::Int(ch as i64))
            .collect(),
    )
}

fn tagged_text(name: &str, text: &str) -> arinsal_etf::OwnedTerm {
    option(name, owned_text(text))
}

fn dist_ctrl_info(process: &mut Process) -> Result<Term, VmError> {
    // Port of erts/emulator/beam/erl_bif_info.c (system_info_1 dist_ctrl), OTP-29.1.1:
    // enumerate the distribution table under its membership lock, then read each entry.
    let entries = crate::node_tables::lock()
        .entries
        .values()
        .filter_map(|entry| {
            let entry = entry.lock();
            // `{dep->sysname, dep->cid}`: the controlling port or process.
            let cid = entry
                .dist
                .as_ref()
                .filter(|_| entry.connected)
                .and_then(|state| {
                    state
                        .port_id
                        .and_then(Term::port)
                        .or_else(|| state.owner.to_term())
                })?;
            Some((entry.name.clone(), cid))
        })
        .map(|(node, cid)| {
            let node = crate::atom_cache::put(&node);
            tuple(process, &[node, cid])
        })
        .collect::<Result<Vec<_>, _>>()?;
    cons_list(process, &entries)
}

fn owned_system_info(
    process: &mut Process,
    value: arinsal_etf::OwnedTerm,
) -> Result<Term, VmError> {
    arinsal_term::from_owned(
        &value,
        &mut arinsal_bifs::ProcessHeapHandle(&mut process.heap),
    )
    .map_err(|_| badarg())
}

fn max_integer(process: &mut Process) -> Result<Term, VmError> {
    const MAX_BIG_BITS: usize = 65_535 * 64;
    let value = (num_bigint::BigInt::from(1_u8) << MAX_BIG_BITS) - 1;
    let mut heap = arinsal_bifs::ProcessHeapHandle(&mut process.heap);
    TermBuilder::new(&mut heap)
        .int_from_bigint(&value)
        .map_err(|_| badarg())
}

// Port of erts/emulator/beam/erl_bif_info.c:5484 (erts_get_ethread_info), OTP-29.1.1.
fn ethread_info(process: &mut Process) -> Result<Term, VmError> {
    use arinsal_etf::OwnedTerm as O;

    fn list(items: Vec<O>) -> O {
        O::List {
            elems: items,
            tail: Box::new(O::Nil),
        }
    }
    fn string(value: &str) -> O {
        list(value.bytes().map(|byte| O::Int(i64::from(byte))).collect())
    }
    /// `erts_bld_cons` of `ethr_native_*_ops()`: the C array is consed so the last HAVE
    /// name is the head of the Erlang list.
    fn ops_list(prefix: &str, ops_c_order: &[&str]) -> O {
        list(
            ops_c_order
                .iter()
                .rev()
                .map(|operation| string(&format!("{prefix}{operation}()")))
                .collect(),
        )
    }
    fn atomic_entry(label: &str, width: &str, name: &str, operations: &[&str]) -> O {
        O::Tuple(vec![
            string(label),
            string(name),
            ops_list(&format!("ethr_native_atomic{width}_"), operations),
        ])
    }

    // Native-atomic impl selected the way `ethread.h` includes a backend (OTP-29.1.1):
    // unless `ETHR_PREFER_GCC_NATIVE_IMPLS`, x86_64 takes `x86_64/ethread.h` → `i386/ethread.h`;
    // other arches take `gcc/ethread.h`.
    #[cfg(target_arch = "x86_64")]
    let entries = {
        // i386/atomic.h HAVE_* names, in `ethr_atomics.c` `native_atomic32_ops` order.
        const I386_ATOMIC_OPS: &[&str] = &[
            "cmpxchg_mb",
            "xchg_mb",
            "set",
            "set_relb",
            "set_mb",
            "add_return_mb",
            "read",
            "add_mb",
            "inc_mb",
            "dec_mb",
        ];
        // i386/ethr_dw_atomic.h: only `ETHR_HAVE_ETHR_NATIVE_DW_ATOMIC_CMPXCHG_MB`.
        // su_dw read/set exist only when `ETHR_SIZEOF_PTR == 4`.
        const I386_DW_OPS: &[&str] = &["cmpxchg_mb"];
        let have_dw = arinsal_sched::sys_time::ethr_x86_have_dw_cmpxchg();
        let sse2 = if arinsal_sched::sys_time::ethr_x86_have_sse2() {
            "yes"
        } else {
            "no"
        };
        // `erts_get_ethread_info` conses from the tail: membar tuples first, then
        // rw-spinlocks, spinlocks, DW, 64-bit, 32-bit. Display order is the reverse.
        vec![
            atomic_entry("32-bit native atomics", "32", "ethread", I386_ATOMIC_OPS),
            atomic_entry("64-bit native atomics", "64", "ethread", I386_ATOMIC_OPS),
            O::Tuple(vec![
                string("Double word native atomics"),
                string(if have_dw { "ethread" } else { "no" }),
                if have_dw {
                    ops_list("ethr_native_dw_atomic_", I386_DW_OPS)
                } else {
                    list(Vec::new())
                },
            ]),
            O::Tuple(vec![string("Native spinlocks"), string("ethread")]),
            O::Tuple(vec![string("Native rw-spinlocks"), string("ethread")]),
            // ETHR_X86_MEMBAR_H__: `ETHR_X86_OUT_OF_ORDER` is undefined by default.
            O::Tuple(vec![string("x86_64 OOO"), string("no")]),
            O::Tuple(vec![string("sse2"), string(sse2)]),
        ]
    };
    #[cfg(not(target_arch = "x86_64"))]
    let entries = {
        // gcc/ethr_atomic.h HAVE_* names, in `ethr_atomics.c` array order, cons-reversed.
        const GCC_ATOMIC_OPS: &[&str] = &[
            "cmpxchg",
            "cmpxchg_acqb",
            "set",
            "set_relb",
            "add_return",
            "add_return_acqb",
            "add_return_relb",
            "read",
            "read_acqb",
            "and_retold",
            "and_retold_acqb",
            "and_retold_relb",
            "or_retold",
            "or_retold_acqb",
            "or_retold_relb",
        ];
        const GCC_SU_DW_OPS: &[&str] = &[
            "cmpxchg",
            "cmpxchg_acqb",
            "set",
            "set_relb",
            "read",
            "read_acqb",
        ];
        vec![
            atomic_entry(
                "32-bit native atomics",
                "32",
                "gcc_atomic_and_sync_builtins",
                GCC_ATOMIC_OPS,
            ),
            atomic_entry(
                "64-bit native atomics",
                "64",
                "gcc_atomic_and_sync_builtins",
                GCC_ATOMIC_OPS,
            ),
            O::Tuple(vec![
                string("Double word native atomics"),
                string("gcc_atomic_and_sync_builtins"),
                ops_list("ethr_native_su_dw_atomic_", GCC_SU_DW_OPS),
            ]),
            O::Tuple(vec![string("Native spinlocks"), string("native-atomics")]),
            O::Tuple(vec![
                string("Native rw-spinlocks"),
                string("native-atomics"),
            ]),
        ]
    };
    arinsal_term::from_owned(
        &list(entries),
        &mut arinsal_bifs::ProcessHeapHandle(&mut process.heap),
    )
    .map_err(|error| VmError::Unsupported(format!("ethread_info result: {error:?}")))
}

pub(crate) fn memory_areas(process: &mut Process) -> Result<Term, VmError> {
    // Port of erts/emulator/beam/erl_alloc.c:2580 (erts_allocated_areas), OTP-29.1.1.
    alloc_atoms::note_allocated_areas();
    let sources = MemorySources::gather(process);
    let atom = sources.atom;
    let code = sources.code;
    // `external_alloc` is the data no alloc_util allocator holds, which `erlang:memory/0` adds
    // to `total` (the JIT keeps its code outside the allocators).
    let areas: [(&str, &[u64]); 19] = [
        ("sys_misc", &[0]),
        ("static", &[0]),
        ("atom_space", &[atom.text, atom.text]),
        ("atom_table", &[atom.table]),
        ("module_table", &[code.module_table]),
        ("export_table", &[code.export_table]),
        ("export_list", &[code.export_list]),
        ("register_table", &[0]),
        ("fun_table", &[code.fun_table]),
        ("fun_list", &[code.fun_list]),
        ("module_refs", &[code.module_refs]),
        ("loaded_code", &[code.loaded_code]),
        ("dist_table", &[0]),
        ("node_table", &[0]),
        ("bif_timer", &[0]),
        ("process_table", &[sources.process_table]),
        ("port_table", &[sources.port_table]),
        ("ets_misc", &[0]),
        ("external_alloc", &[code.loaded_code]),
    ];
    let mut entries = Vec::with_capacity(areas.len());
    for (name, values) in areas {
        let mut fields = vec![atom_term(name)];
        for value in values {
            fields.push(non_neg(process, *value)?);
        }
        entries.push(tuple(process, &fields)?);
    }
    cons_list(process, &entries)
}

fn atom_term(name: &str) -> Term {
    crate::atom_cache::put(name)
}

/// Memory Arinsal keeps in its own structures that erts holds in `erts_alloc` blocks: each field
/// is attributed to the allocator erts would allocate it from ([`MemorySources::blocks_in`]).
#[derive(Clone, Copy)]
pub(crate) struct MemorySources {
    pub(crate) atom: arinsal_term::AtomMemory,
    pub(crate) code: crate::load::CodeTableBytes,
    /// ETS table and segment structures kept outside the `ets_alloc` blocks (`ets_alloc`).
    pub(crate) ets: u64,
    /// Persistent terms (`literal_alloc`).
    pub(crate) persistent: u64,
    pub(crate) process_table: u64,
    pub(crate) port_table: u64,
}

impl MemorySources {
    pub(crate) fn gather(process: &Process) -> Self {
        let (_, persistent) = process.persistent_terms.info();
        let runtime = process.runtime.as_ref();
        Self {
            atom: global_atoms().memory(),
            code: runtime.map_or_else(Default::default, |runtime| {
                runtime.with_active_code(|_, tables| tables.table_bytes())
            }),
            ets: ets_structure_bytes(process),
            persistent: persistent as u64,
            process_table: runtime
                .and_then(|runtime| runtime.scheduler().ok())
                .map_or(0, |scheduler| scheduler.process_table_bytes()),
            port_table: runtime.map_or(0, |runtime| runtime.ports.memory_bytes(&runtime.port_ids)),
        }
    }

    /// Bytes Arinsal holds in its own structures that erts allocates from `allocator`.
    // Port of the ERTS_ALC_T_* to allocator mapping of erts/emulator/beam/erl_alloc.types
    // (ETS data in ets_alloc, persistent terms in literal_alloc, atoms, code tables and the
    // process and port tables in ll_alloc), OTP-29.1.1.
    pub(crate) fn blocks_in(&self, allocator: &str) -> u64 {
        match allocator {
            "ets_alloc" => self.ets,
            "literal_alloc" => self.persistent,
            "ll_alloc" => self
                .atom
                .table
                .saturating_add(self.atom.entries)
                .saturating_add(self.atom.text)
                .saturating_add(self.code.module_table)
                .saturating_add(self.code.export_table)
                .saturating_add(self.code.export_list)
                .saturating_add(self.code.fun_table)
                .saturating_add(self.code.fun_list)
                .saturating_add(self.code.module_refs)
                .saturating_add(self.process_table)
                .saturating_add(self.port_table),
            _ => 0,
        }
    }
}

/// `erlang:memory/0` for the process: the formulas of erts_memory.
// Port of erts/emulator/beam/erl_alloc.c:2190 (erts_memory) and erlang.erl (`memory/0`),
// OTP-29.1.1: totals are sums of allocator block sizes, not of carriers.
pub(crate) fn memory_values(process: &Process) -> [(&'static str, u64); 9] {
    let sources = MemorySources::gather(process);
    let blocks = |allocator: &str| {
        arinsal_alloc::typed::allocator_blocks_bytes(allocator)
            .unwrap_or(0)
            .saturating_add(sources.blocks_in(allocator))
    };
    // The temporary allocator is skipped (erts_memory: "Often not thread safe").
    let mut total = arinsal_alloc::typed::allocator_names()
        .iter()
        .filter(|name| **name != "temp_alloc")
        .fold(0_u64, |sum, name| sum.saturating_add(blocks(name)));
    // `external_alloc`: JIT code is not held by an alloc_util allocator.
    total = total.saturating_add(sources.code.loaded_code);
    let (fix_allocated, fix_used) = fix_process_bytes();
    let base = blocks("eheap_alloc").saturating_add(sources.process_table);
    let processes = base.saturating_add(fix_allocated);
    let processes_used = base.saturating_add(fix_used);
    let atom = sources.atom.table.saturating_add(sources.atom.text);
    let atom_used = atom;
    let code = sources
        .code
        .module_table
        .saturating_add(sources.code.export_table)
        .saturating_add(sources.code.export_list)
        .saturating_add(sources.code.fun_table)
        .saturating_add(sources.code.fun_list)
        .saturating_add(sources.code.module_refs)
        .saturating_add(sources.code.loaded_code);
    [
        ("total", total),
        ("processes", processes),
        ("processes_used", processes_used),
        ("system", total.saturating_sub(processes)),
        ("atom", atom),
        ("atom_used", atom_used),
        ("binary", blocks("binary_alloc")),
        ("code", code),
        ("ets", blocks("ets_alloc")),
    ]
}

/// Bytes of fixed-size process, monitor, and message-reference allocations, as in `erts_memory`.
// Port of erts/emulator/beam/erl_alloc.c:2452-2469 (`add_fix_values` for PROC, MONITOR, and MSG_REF),
// OTP-29.1.1.
pub(crate) fn fix_process_bytes() -> (u64, u64) {
    let instances = arinsal_alloc::typed::instance_count("fix_alloc").unwrap_or(0);
    [
        arinsal_alloc::typed::ErtsAlcType::PROC,
        arinsal_alloc::typed::ErtsAlcType::MONITOR,
        arinsal_alloc::typed::ErtsAlcType::MSG_REF,
    ]
    .into_iter()
    .flat_map(|allocation_type| {
        (0..instances)
            .filter_map(move |instance| arinsal_alloc::typed::fix_bytes(allocation_type, instance))
    })
    .fold((0, 0), |(allocated, used), (a, u)| {
        (allocated + a as u64, used + u as u64)
    })
}

/// The persistent-term update permission owner of process `pid` (erts `updater_process`).
pub(crate) fn persistent_owner(pid: arinsal_sched::Pid) -> u64 {
    pid.data() + 1
}

// Port of erts/emulator/beam/erl_bif_info.c (erts_memory: ERTS_ALC_A_ETS), OTP-29.1.1: the table
// and segment structures Arinsal keeps outside the `ets_alloc` allocator; the object blocks
// (`DbTerm`s) are real `ets_alloc` blocks and counted by the allocator itself.
fn ets_structure_bytes(process: &Process) -> u64 {
    let Some(runtime) = &process.runtime else {
        return 0;
    };
    let schedulers = runtime.scheduler().map_or(1, |s| s.scheduler_count());
    let registry = runtime.ets.read().expect("ets registry");
    registry.total_structure_memory_words(schedulers) as u64 * std::mem::size_of::<usize>() as u64
}

pub(crate) fn statistics(
    process: &mut Process,
    esdp: Option<&arinsal_sched::ErtsSchedulerData<crate::Process>>,
    key: Term,
) -> Result<Term, VmError> {
    let Some(name) = atom_name(key) else {
        return Err(badarg());
    };
    match name {
        "runtime" => {
            let flags = runtime_state(process);
            let (total, delta) = since(runtime_ms(flags), &flags.last_runtime_ms);
            pair(process, total, delta)
        }
        "wall_clock" => {
            let flags = runtime_state(process);
            let (total, delta) = since(wall_ms(flags), &flags.last_wall_ms);
            pair(process, total, delta)
        }
        "reductions" => {
            let flags = runtime_state(process);
            let (total, delta) = since(reduction_total(process, esdp), &flags.last_reductions);
            pair(process, total, delta)
        }
        "exact_reductions" => {
            let flags = runtime_state(process);
            let total = esdp.map_or(0, |esdp| esdp.exact_total_reductions());
            let (total, delta) = since(total, &flags.last_exact_reductions);
            pair(process, total, delta)
        }
        "context_switches" => {
            let total = esdp
                .map(|esdp| esdp.statistics_counters().2)
                .or_else(|| {
                    process
                        .runtime
                        .as_ref()
                        .and_then(|runtime| runtime.scheduler().ok())
                        .map(|scheduler| scheduler.statistics_counters().2)
                })
                .unwrap_or(0);
            // Port of erts/emulator/beam/erl_bif_info.c:4230, OTP-29.1.1.
            pair(process, total, 0)
        }
        "garbage_collection" => triple(
            process,
            runtime_state(process).gc_count.load(Ordering::Relaxed),
            runtime_state(process).gc_words.load(Ordering::Relaxed),
            0,
        ),
        "io" => io_counters(process),
        "run_queue" => non_neg(
            process,
            queue_counts(process, esdp, false, false).iter().sum(),
        ),
        "total_run_queue_lengths" | "total_run_queue_lengths_all" => {
            let all = name == "total_run_queue_lengths_all";
            non_neg(
                process,
                queue_counts(process, esdp, false, all).iter().sum(),
            )
        }
        "run_queue_lengths" | "run_queue_lengths_all" => {
            let all = name == "run_queue_lengths_all";
            int_list(process, &queue_counts(process, esdp, false, all))
        }
        "active_tasks" | "active_tasks_all" => {
            let all = name == "active_tasks_all";
            int_list(process, &queue_counts(process, esdp, true, all))
        }
        "total_active_tasks" | "total_active_tasks_all" => {
            let all = name == "total_active_tasks_all";
            non_neg(process, queue_counts(process, esdp, true, all).iter().sum())
        }
        "run_queues" => int_tuple(process, &queue_counts(process, esdp, false, true)),
        "scheduler_wall_time" => scheduler_wall(process, esdp, false),
        "scheduler_wall_time_all" => scheduler_wall(process, esdp, true),
        "microstate_accounting" => match esdp {
            Some(esdp) => RunCtx::with_current(esdp, |ctx| microstate(process, Some(ctx)))
                .unwrap_or_else(|| microstate(process, None)),
            None => microstate(process, None),
        },
        _ => Err(badarg()),
    }
}

fn system_flag(
    process: &mut Process,
    esdp: &arinsal_sched::ErtsSchedulerData<crate::Process>,
    args: &[Term],
) -> Result<Term, VmError> {
    // Port of erts/emulator/beam/bif.c:4972 (system_flag_2), OTP-29.1.1.
    let Some(name) = atom_name(args[0]) else {
        return Err(badarg());
    };
    match name {
        "multi_scheduling" => multi_scheduling(process, args[1]),
        "schedulers_online" => schedulers_online(process, args[1], false),
        "dirty_cpu_schedulers_online" => schedulers_online(process, args[1], true),
        "fullsweep_after" => fullsweep_after(process, args[1]),
        "min_heap_size" => heap_minimum(process, args[1], true),
        "min_bin_vheap_size" => heap_minimum(process, args[1], false),
        "max_heap_size" => max_heap_flag(process, args[1]),
        "debug_flags" => Ok(Term::atom(arinsal_term::atoms::TRUE)),
        "backtrace_depth" => backtrace_depth(args[1]),
        "trace_control_word" => trace_control_word(process, args[1]),
        "sequential_tracer" => crate::seq_trace::set_system_tracer(process, args[1]),
        "reset_seq_trace" => {
            crate::seq_trace::clear_all();
            Ok(Term::atom(arinsal_term::atoms::TRUE))
        }
        "scheduler_wall_time" => {
            // Port of erts/emulator/beam/bif.c:5174-5176 (system_flag_2), OTP-29.1.1.
            // The export owns the per-process reference count and calls the erts_internal
            // scheduler-wall-time BIF only when the node-wide reference count changes.
            if args[1] != Term::atom(arinsal_term::atoms::TRUE)
                && args[1] != Term::atom(arinsal_term::atoms::FALSE)
            {
                return Err(badarg());
            }
            Err(VmError::TrapExport(crate::ExportTrap::new(
                system_flag_scheduler_wall_time_export(),
                vec![args[1]],
            )))
        }
        "microstate_accounting" => {
            arinsal_sched::RunCtx::with_current(esdp, |ctx| set_microstate(process, ctx, args[1]))
                .unwrap_or_else(|| Err(badarg()))
        }
        "outstanding_system_requests_limit" => outstanding_limit(process, args[1]),
        "scheduling_statistics" => scheduling_statistics(esdp, args[1]),
        "time_offset" if atom_name(args[1]) == Some("finalize") => {
            Ok(crate::atom_cache::put("final"))
        }
        "scheduler_bind_type" => {
            // Port of erts/emulator/beam/bif.c:5284 and
            // erts/emulator/beam/erl_cpu_topology.c:714, OTP-29.1.1.
            warn_deprecated_scheduler_bind(process);
            set_scheduler_bind_type(process, args)
        }
        "cpu_topology" => {
            // Port of erts/emulator/beam/bif.c:5276 and
            // erts/emulator/beam/erl_cpu_topology.c:1348, OTP-29.1.1.
            warn_deprecated_cpu_topology(process);
            set_cpu_topology(process, args[1], "set_cpu_topology")
        }
        "internal_cpu_topology" => {
            // Port of erts/emulator/beam/bif.c:5272 and
            // erts/emulator/beam/erl_cpu_topology.c:1348, OTP-29.1.1.
            set_cpu_topology(process, args[1], "system_flag")
        }
        "erts_alloc" => erts_alloc_flag(process, args[1]),
        "system_logger" => set_system_logger(process, args[1]),
        _ => Err(badarg()),
    }
}

// Port of erts/emulator/beam/erl_cpu_topology.c:1348 (`erts_set_cpu_topology`), OTP-29.1.1.
fn cpu_topology_info(process: &mut Process) -> Result<Term, VmError> {
    let current = runtime_state(process)
        .cpu_topology
        .lock()
        .expect("CPU topology state")
        .clone();
    match current {
        Some(topology) => arinsal_term::from_owned(
            &topology,
            &mut arinsal_bifs::ProcessHeapHandle(&mut process.heap),
        )
        .map_err(|_| badarg()),
        None => detected_cpu_topology_info(process),
    }
}

/// The cpu_topology selectors are answered by the system_info BIF body on OTP's direct path.
// Port of erts/emulator/beam/erl_bif_info.c (system_info_1), OTP-29.1.1.
pub(crate) fn system_info_topology_item(
    process: &mut Process,
    selector: Term,
) -> Option<Result<Term, VmError>> {
    if selector
        .as_atom()
        .and_then(|atom| global_atoms().text(atom))
        == Some("cpu_topology")
    {
        return Some(cpu_topology_info(process));
    }
    let owned = arinsal_term::to_owned(selector).ok()?;
    let arinsal_etf::OwnedTerm::Tuple(parts) = &owned else {
        return None;
    };
    let [
        arinsal_etf::OwnedTerm::Atom(name),
        arinsal_etf::OwnedTerm::Atom(kind),
    ] = parts.as_slice()
    else {
        return None;
    };
    match (name.as_str(), kind.as_str()) {
        // Port of erts/emulator/beam/erl_bif_info.c:2520-2526 (`sizeof(Eterm)` / `sizeof(UWord)`).
        ("wordsize", "internal") => {
            Some(Ok(Term::small(std::mem::size_of::<Term>() as i64).unwrap()))
        }
        ("wordsize", "external") => {
            Some(Ok(Term::small(std::mem::size_of::<usize>() as i64).unwrap()))
        }
        ("wordsize", _) => Some(Err(badarg())),
        ("cpu_topology", "detected") => Some(detected_cpu_topology_info(process)),
        ("cpu_topology", "defined") => Some(defined_cpu_topology_info(process)),
        ("cpu_topology", "used") => Some(cpu_topology_info(process)),
        ("cpu_topology", _) => Some(Err(badarg())),
        _ => None,
    }
}

fn defined_cpu_topology_info(process: &mut Process) -> Result<Term, VmError> {
    let current = runtime_state(process)
        .cpu_topology
        .lock()
        .expect("CPU topology state")
        .clone();
    match current {
        Some(topology) => arinsal_term::from_owned(
            &topology,
            &mut arinsal_bifs::ProcessHeapHandle(&mut process.heap),
        )
        .map_err(|_| badarg()),
        None => Ok(Term::atom(arinsal_term::atoms::UNDEFINED)),
    }
}

// Port of erts/emulator/beam/erl_cpu_topology.c (bld_topology_term) and
// erts/preloaded/src/erlang.erl (format_cpu_topology/cput_i2e), OTP-29.1.1.
fn detected_cpu_topology_info(process: &mut Process) -> Result<Term, VmError> {
    use arinsal_etf::OwnedTerm as O;
    let entries = arinsal_alloc::cpuinfo::cpu_topology();
    if entries.is_empty() {
        return Ok(Term::atom(arinsal_term::atoms::UNDEFINED));
    }
    fn level(entry: &arinsal_alloc::cpuinfo::CpuTopologyEntry, depth: usize) -> i32 {
        match depth {
            0 => entry.node,
            1 => entry.processor,
            2 => entry.processor_node,
            3 => entry.core,
            4 => entry.thread,
            _ => entry.logical,
        }
    }
    fn format(
        entries: &[arinsal_alloc::cpuinfo::CpuTopologyEntry],
        depth: usize,
        first: bool,
    ) -> Vec<O> {
        if entries.is_empty() {
            return Vec::new();
        }
        if depth == 5 {
            return vec![O::Tuple(vec![
                O::Atom("logical".to_owned()),
                O::Int(i64::from(entries[0].logical)),
            ])];
        }
        let mut output = Vec::new();
        let mut start = 0;
        while start < entries.len() {
            let value = level(&entries[start], depth);
            let mut end = start + 1;
            while end < entries.len() && level(&entries[end], depth) == value {
                end += 1;
            }
            let group = &entries[start..end];
            if start == 0 && end == entries.len() && value == -1 {
                return format(group, depth + 1, true);
            }
            if start == 0 && end == entries.len() && first && depth != 1 && depth != 2 {
                return format(group, depth + 1, true);
            }
            let children = format(group, depth + 1, true);
            let tag = match depth {
                0 | 2 => "node",
                1 => "processor",
                3 => "core",
                _ => "thread",
            };
            if depth == 0 && value == -1 {
                output.extend(children);
            } else {
                let children = match children.as_slice() {
                    [only] => only.clone(),
                    _ => O::List {
                        elems: children,
                        tail: Box::new(O::Nil),
                    },
                };
                output.push(O::Tuple(vec![O::Atom(tag.to_owned()), children]));
            }
            start = end;
        }
        output
    }
    let owned = O::List {
        elems: format(entries, 0, true),
        tail: Box::new(O::Nil),
    };
    arinsal_term::from_owned(
        &owned,
        &mut arinsal_bifs::ProcessHeapHandle(&mut process.heap),
    )
    .map_err(|_| badarg())
}

fn set_cpu_topology(
    process: &mut Process,
    value: Term,
    error_function: &str,
) -> Result<Term, VmError> {
    let previous = cpu_topology_info(process)?;
    let new = if value == Term::atom(arinsal_term::atoms::UNDEFINED) {
        None
    } else {
        let owned = arinsal_term::to_owned(value)
            .map_err(|_| bif_error_for(process, error_function, &[value], "badarg"))?;
        if !valid_cpu_topology(&owned) {
            return Err(bif_error_for(process, error_function, &[value], "badarg"));
        }
        Some(canonical_cpu_topology(owned))
    };
    let mut current = runtime_state(process)
        .cpu_topology
        .lock()
        .expect("CPU topology state");
    *current = new;
    Ok(previous)
}

// Port of erts/emulator/beam/erl_cpu_topology.c:714 (`erts_bind_schedulers`), OTP-29.1.1.
fn set_scheduler_bind_type(process: &mut Process, args: &[Term]) -> Result<Term, VmError> {
    let value = args[1];
    #[cfg(target_os = "linux")]
    {
        let names = [
            "default_bind",
            "spread",
            "processor_spread",
            "thread_spread",
            "thread_no_node_processor_spread",
            "no_node_processor_spread",
            "no_node_thread_spread",
            "no_spread",
            "unbound",
        ];
        let Some(name) = atom_name(value).filter(|name| names.contains(name)) else {
            return Err(bif_error(process, "system_flag", args, "badarg"));
        };
        let available = arinsal_alloc::cpuinfo::available_cpu_ids();
        let runtime = process.runtime.as_ref().ok_or_else(badarg)?;
        let scheduler = runtime.scheduler().map_err(|_| badarg())?;
        let old = runtime_state(process)
            .cpu_bind_order
            .lock()
            .expect("CPU bind order")
            .clone()
            .unwrap_or_else(|| "unbound".to_owned());
        let bindings = if name == "unbound" {
            vec![None; scheduler.worker_count()]
        } else {
            let defined = runtime_state(process)
                .cpu_topology
                .lock()
                .expect("CPU topology state")
                .clone();
            let entries = defined
                .as_ref()
                .map(topology_bind_entries)
                .unwrap_or_else(|| arinsal_alloc::cpuinfo::cpu_topology().to_vec());
            let Some(topology) = arinsal_alloc::cpuinfo::cpu_bind_ordered_entries(&entries, name)
            else {
                return Err(bif_error(process, "system_flag", args, "badarg"));
            };
            let cpus = topology
                .into_iter()
                .filter(|entry| {
                    usize::try_from(entry.logical)
                        .ok()
                        .is_some_and(|cpu| available.contains(&cpu))
                })
                .map(|entry| Some(entry.logical as usize))
                .collect::<Vec<_>>();
            if cpus.is_empty() {
                return Err(bif_error(process, "system_flag", args, "badarg"));
            }
            (0..scheduler.worker_count())
                .map(|index| cpus.get(index).copied().flatten())
                .collect()
        };
        if !scheduler.set_cpu_bindings(&bindings) {
            return Err(bif_error(process, "system_flag", args, "badarg"));
        }
        let stored_name = if name == "default_bind" {
            "thread_no_node_processor_spread"
        } else {
            name
        };
        *runtime_state(process)
            .cpu_bind_order
            .lock()
            .expect("CPU bind order") = Some(stored_name.to_owned());
        Ok(crate::atom_cache::put(&old))
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = value;
        if value == crate::atom_cache::put("unbound") {
            Ok(crate::atom_cache::put("unbound"))
        } else {
            Err(bif_error(process, "system_flag", args, "notsup"))
        }
    }
}

// Port of erts/emulator/beam/erl_cpu_topology.c (erts_set_cpu_topology,
// create_tmp_cpu_topology_copy), OTP-29.1.1.
#[cfg(target_os = "linux")]
fn topology_bind_entries(
    topology: &arinsal_etf::OwnedTerm,
) -> Vec<arinsal_alloc::cpuinfo::CpuTopologyEntry> {
    use arinsal_alloc::cpuinfo::CpuTopologyEntry;
    use arinsal_etf::OwnedTerm as O;

    fn children(term: &O) -> Vec<&O> {
        match term {
            O::List { elems, tail } if matches!(tail.as_ref(), O::Nil) => elems.iter().collect(),
            term => vec![term],
        }
    }

    fn append(
        siblings: &[&O],
        parent: &str,
        inherited: CpuTopologyEntry,
        entries: &mut Vec<CpuTopologyEntry>,
    ) {
        for (index, term) in siblings.iter().enumerate() {
            let O::Tuple(fields) = term else { continue };
            let (Some(O::Atom(tag)), Some(child)) = (fields.first(), fields.last()) else {
                continue;
            };
            let mut entry = inherited;
            let Ok(id) = i32::try_from(index) else {
                continue;
            };
            match tag.as_str() {
                "node" if parent == "processor" => entry.processor_node = id,
                "node" => entry.node = id,
                "processor" => entry.processor = id,
                "core" => entry.core = id,
                "thread" => entry.thread = id,
                "logical" => {
                    let O::Int(logical) = child else { continue };
                    let Ok(logical) = i32::try_from(*logical) else {
                        continue;
                    };
                    entry.logical = logical;
                    entries.push(entry);
                    continue;
                }
                _ => continue,
            }
            append(&children(child), tag, entry, entries);
        }
    }

    let O::List { elems, tail } = topology else {
        return Vec::new();
    };
    if !matches!(tail.as_ref(), O::Nil) {
        return Vec::new();
    }
    let mut entries = Vec::new();
    let empty = CpuTopologyEntry {
        node: -1,
        processor: -1,
        processor_node: -1,
        core: -1,
        thread: -1,
        logical: -1,
    };
    append(
        &elems.iter().collect::<Vec<_>>(),
        "root",
        empty,
        &mut entries,
    );
    entries
}

// The Erlang wrapper accepts the historical {Tag, [], Children} spelling and
// formats singleton core/thread levels away after assigning their implicit id 0.
fn canonical_cpu_topology(topology: arinsal_etf::OwnedTerm) -> arinsal_etf::OwnedTerm {
    use arinsal_etf::OwnedTerm as O;

    fn node(term: &O) -> O {
        let O::Tuple(fields) = term else {
            return term.clone();
        };
        let (tag, child) = match fields.as_slice() {
            [O::Atom(tag), child] => (tag.as_str(), child),
            [O::Atom(tag), O::Nil, child] => (tag.as_str(), child),
            _ => return term.clone(),
        };
        let children = match child {
            O::List { elems, tail } if matches!(tail.as_ref(), O::Nil) => O::List {
                elems: elems.iter().map(node).collect(),
                tail: Box::new(O::Nil),
            },
            child => node(child),
        };
        let children = match &children {
            O::Tuple(fields) if matches!(fields.first(), Some(O::Atom(name)) if name == "core" || name == "thread") => {
                fields.get(1).cloned().unwrap_or(O::Nil)
            }
            O::List { elems, tail } if elems.len() == 1 && matches!(tail.as_ref(), O::Nil) => {
                match &elems[0] {
                    O::Tuple(fields) if matches!(fields.first(), Some(O::Atom(name)) if name == "core" || name == "thread") => {
                        fields.get(1).cloned().unwrap_or(O::Nil)
                    }
                    _ => O::List {
                        elems: elems.clone(),
                        tail: tail.clone(),
                    },
                }
            }
            _ => children,
        };
        O::Tuple(vec![O::Atom(tag.into()), children])
    }

    match &topology {
        O::List { elems, tail } => O::List {
            elems: elems.iter().map(node).collect(),
            tail: tail.clone(),
        },
        _ => topology,
    }
}

fn valid_cpu_topology(topology: &arinsal_etf::OwnedTerm) -> bool {
    use arinsal_etf::OwnedTerm;

    let OwnedTerm::List { elems, tail } = topology else {
        return false;
    };
    if !matches!(tail.as_ref(), OwnedTerm::Nil) || elems.is_empty() {
        return false;
    }
    fn visit(node: &OwnedTerm, parent: &str, logical_ids: &mut HashSet<i64>) -> bool {
        let OwnedTerm::Tuple(fields) = node else {
            return false;
        };
        let (tag, child) = match fields.as_slice() {
            [OwnedTerm::Atom(tag), child] => (tag.as_str(), child),
            [OwnedTerm::Atom(tag), OwnedTerm::Nil, child] => (tag.as_str(), child),
            _ => return false,
        };
        let allowed = matches!(
            (parent, tag),
            ("root", "node" | "processor" | "core" | "thread")
                | ("node", "processor" | "core" | "thread" | "logical")
                | ("processor", "node" | "core" | "thread" | "logical")
                | ("core", "thread" | "logical")
                | ("thread", "logical")
        );
        if !allowed {
            return false;
        }
        if tag == "logical" {
            let OwnedTerm::Int(id) = child else {
                return false;
            };
            return (0..65_536).contains(id) && logical_ids.insert(*id);
        }
        let mut children = Vec::new();
        match child {
            OwnedTerm::List { elems, tail } if matches!(tail.as_ref(), OwnedTerm::Nil) => {
                children.extend(elems);
            }
            _ => children.push(child),
        }
        let sibling_tag = children.first().and_then(|child| match child {
            OwnedTerm::Tuple(fields) => fields.first().and_then(|tag| match tag {
                OwnedTerm::Atom(tag) => Some(tag.as_str()),
                _ => None,
            }),
            _ => None,
        });
        !children.is_empty()
            && sibling_tag.is_some()
            && children
                .into_iter()
                .all(|child| {
                    let same_tag = match &child {
                        OwnedTerm::Tuple(fields) => matches!(fields.first(), Some(OwnedTerm::Atom(child_tag)) if Some(child_tag.as_str()) == sibling_tag),
                        _ => false,
                    };
                    same_tag && visit(child, tag, logical_ids)
                })
    }
    let mut logical_ids = HashSet::new();
    elems
        .iter()
        .all(|node| visit(node, "root", &mut logical_ids))
        && !logical_ids.is_empty()
}

/// `erts_fake_scheduler_bindings`: bind-order sort of the used topology, as a tuple of logical ids.
// Port of erts/emulator/beam/erl_cpu_topology.c:840 (erts_fake_scheduler_bindings), OTP-29.1.1.
pub(crate) fn fake_scheduler_bindings(process: &mut Process, how: &str) -> Result<Term, VmError> {
    if how == "unbound" {
        return Ok(Term::atom(arinsal_term::atoms::FALSE));
    }
    let defined = runtime_state(process)
        .cpu_topology
        .lock()
        .expect("CPU topology state")
        .clone();
    let entries = {
        #[cfg(target_os = "linux")]
        {
            defined
                .as_ref()
                .map(topology_bind_entries)
                .unwrap_or_else(|| arinsal_alloc::cpuinfo::cpu_topology().to_vec())
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = defined;
            arinsal_alloc::cpuinfo::cpu_topology().to_vec()
        }
    };
    if entries.is_empty() {
        return Ok(Term::atom(arinsal_term::atoms::FALSE));
    }
    let Some(sorted) = arinsal_alloc::cpuinfo::cpu_bind_ordered_entries(&entries, how) else {
        return Err(badarg());
    };
    if sorted.is_empty() {
        return tuple(process, &[]);
    }
    let logicals = sorted
        .iter()
        .map(|entry| Term::small(i64::from(entry.logical)).ok_or_else(badarg))
        .collect::<Result<Vec<_>, _>>()?;
    tuple(process, &logicals)
}

/// Which CPU-groups map `system_info` is building.
// Port of erts/emulator/beam/erl_cpu_topology.c (`reader_groups` vs `decentralized_counter_groups`).
enum CpuGroupsKind {
    Reader,
    DecentralizedCounter,
}

/// `erlang:system_info(reader_groups_map | decentralized_counter_groups_map)`.
// Port of erts/emulator/beam/erl_cpu_topology.c:1853-1869 and :1710-1721, OTP-29.1.1.
fn cpu_groups_map_info(process: &mut Process, kind: CpuGroupsKind) -> Result<Term, VmError> {
    let groups = default_cpu_groups(kind);
    if groups <= 0 {
        return Ok(Term::NIL);
    }
    reader_groups_map(process, groups)
}

/// Group count from `erts_early_init_cpu_topology` with the default max (`+rg` / flxctr caps).
// Port of erts/emulator/beam/erl_cpu_topology.c:1705-1721, OTP-29.1.1.
fn default_cpu_groups(kind: CpuGroupsKind) -> i64 {
    const ERTS_MAX_READER_GROUPS: i64 = 64;
    const ERTS_MAX_FLXCTR_GROUPS: i64 = 256;
    let no_schedulers = i64::try_from(schedulers_total()).unwrap_or(i64::MAX);
    let configured = i64::try_from(arinsal_alloc::cpuinfo::cpu_info().configured).unwrap_or(-1);
    let mut max_main_threads = if configured <= 0 { -1 } else { configured };
    if max_main_threads > no_schedulers || max_main_threads < 0 {
        max_main_threads = no_schedulers;
    }
    match kind {
        CpuGroupsKind::Reader => {
            let mut groups = max_main_threads;
            if groups <= 1 || ERTS_MAX_READER_GROUPS <= 1 {
                groups = 0;
            }
            if groups > ERTS_MAX_READER_GROUPS {
                groups = ERTS_MAX_READER_GROUPS;
            }
            groups
        }
        CpuGroupsKind::DecentralizedCounter => {
            let mut groups = max_main_threads;
            if groups <= 1 || ERTS_MAX_FLXCTR_GROUPS <= 1 {
                groups = 1;
            }
            if groups > ERTS_MAX_FLXCTR_GROUPS {
                groups = ERTS_MAX_FLXCTR_GROUPS;
            }
            groups
        }
    }
}

/// Build OTP's test reader-group assignment for the currently defined topology.
// Port of erts/emulator/beam/erl_cpu_topology.c:1834-1848 and :1918-2256, OTP-29.1.1.
pub(crate) fn reader_groups_map(process: &mut Process, groups: i64) -> Result<Term, VmError> {
    use arinsal_etf::OwnedTerm as O;

    if groups <= 0 {
        return Err(badarg());
    }
    let topology = runtime_state(process)
        .cpu_topology
        .lock()
        .expect("CPU topology state")
        .clone();

    // The group builder only needs the ordered hierarchy levels associated with
    // each logical processor. The synthetic ids preserve sibling boundaries.
    #[derive(Clone, Copy)]
    struct Cpu {
        level: [i32; 6],
    }
    fn visit(term: &O, parent: [i32; 6], parent_tag: &str, rows: &mut Vec<Cpu>) -> bool {
        let O::Tuple(fields) = term else { return false };
        let (tag, child) = match fields.as_slice() {
            [O::Atom(tag), child] => (tag.as_str(), child),
            [O::Atom(tag), O::Nil, child] => (tag.as_str(), child),
            _ => return false,
        };
        let rank = match tag {
            "node" => 0,
            "processor" => 1,
            "core" => 3,
            "thread" => 4,
            "logical" => 5,
            _ => return false,
        };
        let allowed = matches!(
            (parent_tag, tag),
            ("root", "node" | "processor" | "core" | "thread")
                | ("node", "processor" | "core" | "thread" | "logical")
                | ("processor", "node" | "core" | "thread" | "logical")
                | ("core", "thread" | "logical")
                | ("thread", "logical")
        );
        if !allowed {
            return false;
        }
        if rank == 5 {
            let O::Int(id) = child else { return false };
            let Ok(id) = i32::try_from(*id) else {
                return false;
            };
            let mut level = parent;
            level[5] = id;
            if level[1] < 0 {
                level[1] = 0;
            }
            if level[3] < 0 {
                level[3] = 0;
            }
            if level[4] < 0 {
                level[4] = 0;
            }
            rows.push(Cpu { level });
            return true;
        }
        let mut level = parent;
        let field = if rank == 0 && parent_tag == "processor" {
            2
        } else {
            rank as usize
        };
        level[field] = parent[field].max(0);
        if field == 2 {
            level[0] = parent[0];
        }
        let children = match child {
            O::List { elems, tail } if matches!(tail.as_ref(), O::Nil) => elems.clone(),
            other => vec![other.clone()],
        };
        if children.is_empty() {
            return false;
        }
        let sibling_tag = children.first().and_then(|child| match child {
            O::Tuple(fields) => fields.first().and_then(|tag| match tag {
                O::Atom(tag) => Some(tag.clone()),
                _ => None,
            }),
            _ => None,
        });
        if sibling_tag.is_none() {
            return false;
        }
        for (next, child) in children.into_iter().enumerate() {
            let O::Tuple(fields) = &child else {
                return false;
            };
            let child_tag = match fields.first() {
                Some(O::Atom(tag)) => tag.as_str(),
                _ => return false,
            };
            if sibling_tag.as_deref() != Some(child_tag) {
                return false;
            }
            let child_rank = match child_tag {
                "node" => 0,
                "processor" => 1,
                "core" => 3,
                "thread" => 4,
                "logical" => 5,
                _ => return false,
            };
            let target_field = if child_rank == 0 && rank == 1 {
                2
            } else {
                child_rank as usize
            };
            let mut child_parent = level;
            child_parent[target_field] = i32::try_from(next).unwrap_or(i32::MAX);
            if !visit(&child, child_parent, tag, rows) {
                return false;
            }
        }
        true
    }

    let mut rows = Vec::new();
    match topology.as_ref() {
        Some(O::List { elems, tail }) if matches!(tail.as_ref(), O::Nil) => {
            let root = [-1; 6];
            let mut root_ids = [0_i32; 6];
            for term in elems {
                let O::Tuple(fields) = term else {
                    return Err(badarg());
                };
                let tag = match fields.first() {
                    Some(O::Atom(tag)) => tag.as_str(),
                    _ => return Err(badarg()),
                };
                let field = match tag {
                    "node" => 0,
                    "processor" => 1,
                    "core" => 3,
                    "thread" => 4,
                    _ => return Err(badarg()),
                };
                let mut parent = root;
                parent[field] = root_ids[field];
                root_ids[field] += 1;
                if !visit(term, parent, "root", &mut rows) {
                    return Err(badarg());
                }
            }
        }
        _ => {
            // erts_debug_reader_groups_map: make_cpu_groups_map uses the used (detected) topology
            // when none is defined.
            for entry in arinsal_alloc::cpuinfo::cpu_topology() {
                rows.push(Cpu {
                    level: [
                        entry.node,
                        entry.processor,
                        entry.processor_node,
                        entry.core,
                        entry.thread,
                        entry.logical,
                    ],
                });
            }
        }
    }
    if rows.is_empty() {
        return Ok(Term::NIL);
    }

    // Port of make_available_cpu_topology: count changes at each level.
    let mut counts = [-1_i32; 6];
    let mut previous = [-2_i32; 6];
    for row in &mut rows {
        let raw_levels = row.level;
        let mut changed_at = 5;
        for level in 0..5 {
            if previous[level] != raw_levels[level] {
                changed_at = level;
                break;
            }
        }
        for count in counts.iter_mut().skip(changed_at) {
            *count += 1;
        }
        row.level[..5].copy_from_slice(&counts[..5]);
        previous = raw_levels;
    }
    let mut no = counts;
    for count in &mut no {
        *count += 1;
    }

    // Port of erts/emulator/beam/erl_cpu_topology.c:2087-2256 (make_cpu_groups_map,
    // sub_levels, write_cpu_groups), OTP-29.1.1.
    let groups = groups as usize;
    let spread = (0..4)
        .find(|&level| no[level] as usize > groups)
        .unwrap_or(3);
    let mut assigned = vec![0_i32; rows.len()];
    if no[spread] as usize <= groups {
        let mut cg = -1;
        let mut last = -1;
        for (ix, row) in rows.iter().enumerate() {
            if last != row.level[spread] {
                cg += 1;
                last = row.level[spread];
            }
            assigned[ix] = cg;
        }
    } else {
        // (id, sub_levels, cpu_groups); `tl` is the level above the spread level, -1 for none.
        let tl = spread as isize - 1;
        let toplevels = if spread == 0 {
            1
        } else {
            no[spread - 1] as usize
        };
        let mut counts: Vec<(i32, usize, usize)> = Vec::with_capacity(toplevels);
        if toplevels == 1 {
            counts.push((0, no[spread] as usize, groups));
        } else {
            let tl = tl as usize;
            let mut cgs = groups;
            let cgs_per_tl = cgs / toplevels;
            let mut a = 0;
            for _ in 0..toplevels {
                let id = rows[a].level[tl];
                let mut last = -1;
                let mut sub = 0;
                loop {
                    if last != rows[a].level[spread] {
                        sub += 1;
                        last = rows[a].level[spread];
                    }
                    a += 1;
                    if !(a < rows.len() && id == rows[a].level[tl]) {
                        break;
                    }
                }
                counts.push((id, sub, 0));
            }
            counts.sort_by(|x, y| y.1.cmp(&x.1).then(x.0.cmp(&y.0)));
            for entry in &mut counts {
                if entry.1 < cgs_per_tl {
                    entry.2 = entry.1;
                    cgs -= entry.1;
                } else {
                    entry.2 = cgs_per_tl;
                    cgs -= cgs_per_tl;
                }
            }
            while cgs > 0 {
                let mut progressed = false;
                for entry in &mut counts {
                    if entry.1 == entry.2 {
                        break;
                    }
                    entry.2 += 1;
                    progressed = true;
                    cgs -= 1;
                    if cgs == 0 {
                        break;
                    }
                }
                // The C loop spins forever here; no group can be placed, so it is badarg.
                if !progressed {
                    return Err(badarg());
                }
            }
            counts.sort_by_key(|entry| entry.0);
        }
        let mut a = 0;
        let mut cg = -1_i32;
        let mut ix = 0;
        while a < rows.len() {
            let (id, sub_levels, cpu_groups) = counts[ix];
            // The C code divides by zero when fewer groups than top levels were requested.
            let (Some(per_group), Some(xsl)) = (
                sub_levels.checked_div(cpu_groups),
                sub_levels.checked_rem(cpu_groups),
            ) else {
                return Err(badarg());
            };
            let xsl_cg_lim = (cpu_groups - xsl) as i32 + cg + 1;
            let mut sls = 0;
            let mut last = -1;
            loop {
                if last != rows[a].level[spread] {
                    if sls == 0 {
                        sls = per_group;
                        cg += 1;
                        if cg >= xsl_cg_lim {
                            sls += 1;
                        }
                    }
                    last = rows[a].level[spread];
                    sls -= 1;
                }
                assigned[a] = cg;
                a += 1;
                if !(a < rows.len() && (tl < 0 || rows[a].level[tl as usize] == id)) {
                    break;
                }
            }
            ix += 1;
        }
    }
    let mut pairs = rows
        .iter()
        .zip(assigned)
        .map(|(row, group)| (row.level[5], group))
        .collect::<Vec<_>>();
    pairs.sort_unstable_by_key(|(logical, _)| *logical);
    owned_system_info(
        process,
        O::List {
            elems: pairs
                .into_iter()
                .map(|(logical, group)| {
                    O::Tuple(vec![O::Int(logical.into()), O::Int(i64::from(group + 1))])
                })
                .collect(),
            tail: Box::new(O::Nil),
        },
    )
}

// Port of erts/emulator/beam/bif.c (system_flag_2: `erts_send_warning_to_logger_str` with
// the caller's group leader), OTP-29.1.1.
fn send_deprecation_warning(process: &mut Process, text: &str) {
    let (Some(runtime), Some(pid)) = (process.runtime, process.self_pid()) else {
        return;
    };
    let group_leader = process
        .group_leader
        .and_then(|leader| leader.to_term())
        .unwrap_or(Term::NIL);
    crate::utils::send_warning_to_logger_str(runtime, pid, group_leader, text);
}

fn warn_deprecated_scheduler_bind(process: &mut Process) {
    send_deprecation_warning(
        process,
        "A call to erlang:system_flag(scheduler_bind_type, _) was\nmade. The scheduler_bind_type argument is deprecated and\nscheduled for removal in Erlang/OTP 18. For more\ninformation see the erlang:system_flag/2 documentation.\n",
    );
}

fn warn_deprecated_cpu_topology(process: &mut Process) {
    send_deprecation_warning(
        process,
        "A call to erlang:system_flag(cpu_topology, _) was made.\nThe cpu_topology argument is deprecated and scheduled\nfor removal in Erlang/OTP 18. For more information\nsee the erlang:system_flag/2 documentation.\n",
    );
}

fn bif_error_for(_process: &mut Process, function: &str, args: &[Term], reason: &str) -> VmError {
    let mut trap = crate::exceptions::Trap::error(crate::atom_cache::put(reason));
    trap.top = Some(crate::stacktrace::TopFrame::Bif {
        module: global_atoms().intern("erlang").expect("built-in atom"),
        function: global_atoms().intern(function).expect("system BIF atom"),
        args: match crate::stacktrace::BifArgs::from_terms(args) {
            Ok(args) => args,
            Err(error) => return error,
        },
        info: crate::stacktrace::BifErrorInfo::Plain,
    });
    VmError::Trap(trap)
}

fn bif_error(process: &mut Process, function: &str, args: &[Term], reason: &str) -> VmError {
    bif_error_for(process, function, args, reason)
}

// Port of erts/emulator/beam/erl_alloc.c:3445 (`erts_alloc_set_dyn_param`), OTP-29.1.1.
fn erts_alloc_flag(process: &mut Process, value: Term) -> Result<Term, VmError> {
    let owned = arinsal_term::to_owned(value).map_err(|_| {
        bif_error_for(
            process,
            "system_flag",
            &[crate::atom_cache::put("erts_alloc"), value],
            "badarg",
        )
    })?;
    let arinsal_etf::OwnedTerm::Tuple(ref items) = owned else {
        return Err(bif_error_for(
            process,
            "system_flag",
            &[crate::atom_cache::put("erts_alloc"), value],
            "badarg",
        ));
    };
    let [
        arinsal_etf::OwnedTerm::Atom(allocator),
        arinsal_etf::OwnedTerm::Atom(parameter),
        integer,
    ] = items.as_slice()
    else {
        return Err(bif_error_for(
            process,
            "system_flag",
            &[crate::atom_cache::put("erts_alloc"), value],
            "badarg",
        ));
    };
    let amount = match integer {
        arinsal_etf::OwnedTerm::Int(amount) => u64::try_from(*amount).ok(),
        arinsal_etf::OwnedTerm::BigInt(amount) => num_traits::ToPrimitive::to_u64(amount),
        _ => None,
    };
    let Some(amount) = amount else {
        return Err(bif_error_for(
            process,
            "system_flag",
            &[crate::atom_cache::put("erts_alloc"), value],
            "badarg",
        ));
    };
    const ALLOCATORS: &[&str] = &[
        "temp_alloc",
        "sl_alloc",
        "std_alloc",
        "ll_alloc",
        "eheap_alloc",
        "ets_alloc",
        "fix_alloc",
        "literal_alloc",
        "binary_alloc",
        "driver_alloc",
        "sys_alloc",
        "test_alloc",
    ];
    if !ALLOCATORS.contains(&allocator.as_str()) {
        return Err(bif_error_for(
            process,
            "system_flag",
            &[crate::atom_cache::put("erts_alloc"), value],
            "badarg",
        ));
    }
    // Only alloc_util allocators accept dynamic parameters, and only `sbct`.
    // Port of erts/emulator/beam/erl_alloc.c:3445 (`erts_alloc_set_dyn_param`), OTP-29.1.1.
    let schedulers = arinsal_alloc::cpuinfo::default_schedulers().0;
    let configured = arinsal_args::active_allocator_options();
    let enabled = default_allocator(allocator, schedulers).is_some_and(|mut spec| {
        apply_allocator_overrides(&mut spec, allocator, &configured.flags, schedulers);
        spec.enabled
    });
    if !enabled || parameter != "sbct" {
        return Ok(Term::atom(arinsal_term::atoms::NOTSUP));
    }
    let accepted = usize::try_from(amount)
        .ok()
        .and_then(|amount| arinsal_alloc::typed::try_set_dyn_sbct(allocator, amount));
    if accepted != Some(true) {
        return Ok(Term::atom(arinsal_term::atoms::NOTSUP));
    }
    DYN_SBCT
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert(allocator.clone(), amount);
    Ok(Term::atom(arinsal_term::atoms::OK))
}

/// Dynamic `sbct` values set through `system_flag(erts_alloc, ...)`, by allocator name.
static DYN_SBCT: std::sync::LazyLock<std::sync::Mutex<std::collections::HashMap<String, u64>>> =
    std::sync::LazyLock::new(Default::default);

pub(crate) fn set_system_logger(process: &Process, value: Term) -> Result<Term, VmError> {
    // Port of erts/emulator/beam/erl_trace.c:2486, OTP-29.1.1.
    if value != Term::atom(arinsal_term::atoms::LOGGER)
        && value != Term::atom(arinsal_term::atoms::UNDEFINED)
        && value.as_pid().is_none()
    {
        return Err(badarg());
    }
    let mut current = runtime_state(process)
        .system_logger
        .lock()
        .expect("system logger");
    Ok(std::mem::replace(&mut *current, value))
}

fn set_scheduler_wall_enabled(
    process: &Process,
    esdp: &arinsal_sched::ErtsSchedulerData<crate::Process>,
    enable: bool,
) -> Result<Term, VmError> {
    let mut state = runtime_state(process)
        .sched_wall
        .lock()
        .expect("scheduler wall time");
    let previous = state.is_some();
    if enable && state.is_none() {
        *state = Some(SchedBase {
            started: Instant::now(),
            active_ns: Vec::new(),
        });
    } else if !enable {
        *state = None;
    }
    drop(state);
    set_runtime_accounting(process, esdp);
    if enable && !previous {
        let active_ns = scheduler_stats(process, Some(esdp))
            .map_or_else(Vec::new, |stats| all_active_ns(&stats));
        runtime_state(process)
            .sched_wall
            .lock()
            .expect("scheduler wall time")
            .as_mut()
            .unwrap()
            .active_ns = active_ns;
    }
    Ok(Term::atom(if previous {
        arinsal_term::atoms::TRUE
    } else {
        arinsal_term::atoms::FALSE
    }))
}

fn set_runtime_accounting(
    process: &Process,
    esdp: &arinsal_sched::ErtsSchedulerData<crate::Process>,
) {
    let enabled = runtime_state(process)
        .sched_wall
        .lock()
        .expect("scheduler wall time")
        .is_some();
    if let Some(scheduler) = process
        .runtime
        .as_ref()
        .and_then(|runtime| runtime.scheduler().ok())
    {
        scheduler.set_accounting_enabled(enabled);
    }
    esdp.set_wall_accounting_enabled(enabled);
}

/// Statistics counters and bookkeeping of one runtime; erts keeps them in emulator globals.
pub(crate) struct StatisticsState {
    pub(crate) last_reductions: AtomicU64,
    pub(crate) last_exact_reductions: AtomicU64,
    pub(crate) gc_count: AtomicU64,
    pub(crate) gc_words: AtomicU64,
    last_runtime_ms: AtomicU64,
    last_wall_ms: AtomicU64,
    cpu_origin_ns: u64,
    wall_origin: Instant,
    cpu_topology: Mutex<Option<arinsal_etf::OwnedTerm>>,
    cpu_bind_order: Mutex<Option<String>>,
    sched_wall: Mutex<Option<SchedBase>>,
    system_logger: Mutex<Term>,
}

/// `erlang:system_flag/2` state of one runtime.
#[derive(Clone)]
pub(crate) struct SystemFlags {
    thread_pool_size: usize,
    schedulers_online: usize,
    schedulers_total: usize,
    dirty_cpu_online: usize,
    dirty_cpu_total: usize,
    dirty_io_total: usize,
    trace_word: i64,
    outstanding: u64,
}

impl StatisticsState {
    pub(crate) fn new(origins: StatisticsOrigins) -> Self {
        Self {
            last_reductions: AtomicU64::new(0),
            last_exact_reductions: AtomicU64::new(0),
            gc_count: AtomicU64::new(0),
            gc_words: AtomicU64::new(0),
            last_runtime_ms: AtomicU64::new(0),
            last_wall_ms: AtomicU64::new(0),
            cpu_origin_ns: origins.cpu_ns,
            wall_origin: origins.wall,
            cpu_topology: Mutex::new(None),
            cpu_bind_order: Mutex::new(None),
            sched_wall: Mutex::new(None),
            system_logger: Mutex::new(Term::atom(arinsal_term::atoms::LOGGER)),
        }
    }
}

fn runtime_state(process: &Process) -> &StatisticsState {
    static UNATTACHED: OnceLock<StatisticsState> = OnceLock::new();
    process
        .runtime
        .as_ref()
        .map(|runtime| &runtime.statistics)
        .unwrap_or_else(|| {
            UNATTACHED.get_or_init(|| StatisticsState::new(StatisticsOrigins::now()))
        })
}

pub(crate) struct GcSpawnDefaults {
    pub(crate) fullsweep_after: u16,
    pub(crate) max_heap_size: crate::process::MaxHeap,
    pub(crate) min_bin_vheap_size: i64,
}

pub(crate) fn gc_spawn_defaults(runtime: Option<&crate::process::Runtime>) -> GcSpawnDefaults {
    let defaults = gc_defaults(runtime);
    GcSpawnDefaults {
        fullsweep_after: defaults.max_gen_gcs(),
        max_heap_size: defaults.max_heap(),
        min_bin_vheap_size: defaults.min_bin_vheap_size(),
    }
}

/// The GC defaults a spawn reads: erts' `H_MIN_SIZE`, `BIN_VH_MIN_SIZE`, `H_MAX_SIZE` and
/// `H_MAX_FLAGS` globals and the `erts_max_gen_gcs` atomic.
///
/// Port of erts/emulator/beam/erl_process.c (erl_create_process and erts_parse_spawn_opts read
/// them without a lock) and bif.c (system_flag_2 writes them), OTP-29.1.1. erts writes the plain
/// globals under a thread-progress block; each value here is one atomic word, so a reader sees
/// either the old or the new value. `H_MAX_SIZE` and `H_MAX_FLAGS` share one word so a spawn
/// never pairs a new size with old flags.
pub(crate) struct GcDefaults {
    min_heap_size: AtomicI64,
    min_bin_vheap_size: AtomicI64,
    max_gen_gcs: AtomicU32,
    max_heap: AtomicU64,
    /// `SPO_ASYNC_DIST` of `erts_default_spo_flags`; only `+pad` writes it, before any spawn.
    async_dist: bool,
}

const MAX_HEAP_KILL: u64 = 1;
const MAX_HEAP_LOG: u64 = 1 << 1;
const MAX_HEAP_INCLUDE_SHARED_BINARIES: u64 = 1 << 2;
const MAX_HEAP_FLAG_BITS: u32 = 3;

impl GcDefaults {
    /// Values a runtime boots with, from the command line and the environment.
    pub(crate) fn boot() -> Self {
        let emulator = arinsal_args::active_emulator_flags();
        let defaults = Self {
            // Port of erts/emulator/beam/erl_init.c (erl_start, +hms), OTP-29.1.1.
            min_heap_size: AtomicI64::new(
                emulator
                    .min_heap_size
                    .map(|words| {
                        let requested = usize::try_from(words).unwrap_or(usize::MAX);
                        arinsal_term::erts_next_heap_size(requested, 0) as i64
                    })
                    .unwrap_or(233),
            ),
            min_bin_vheap_size: AtomicI64::new(
                emulator
                    .min_binary_heap_size
                    .map(|words| {
                        let requested = usize::try_from(words).unwrap_or(usize::MAX);
                        arinsal_term::erts_next_heap_size(requested, 0) as i64
                    })
                    .unwrap_or(46_422),
            ),
            // Port of erts/emulator/beam/erl_init.c (erl_start, `ERL_FULLSWEEP_AFTER`), OTP-29.1.1.
            max_gen_gcs: AtomicU32::new(u32::from(
                std::env::var("ERL_FULLSWEEP_AFTER")
                    .ok()
                    .map(|value| value.trim().parse::<i64>().unwrap_or(0) as u16)
                    .unwrap_or(u16::MAX),
            )),
            max_heap: AtomicU64::new(0),
            // Port of erts/emulator/beam/erl_init.c (erl_start, -pad), OTP-29.1.1.
            async_dist: emulator.async_dist == Some(true),
        };
        defaults.set_max_heap(crate::process::MaxHeap::default());
        defaults
    }

    pub(crate) fn min_heap_size(&self) -> i64 {
        self.min_heap_size.load(Ordering::Relaxed)
    }

    pub(crate) fn min_bin_vheap_size(&self) -> i64 {
        self.min_bin_vheap_size.load(Ordering::Relaxed)
    }

    pub(crate) fn async_dist(&self) -> bool {
        self.async_dist
    }

    pub(crate) fn max_gen_gcs(&self) -> u16 {
        self.max_gen_gcs.load(Ordering::Relaxed) as u16
    }

    pub(crate) fn max_heap(&self) -> crate::process::MaxHeap {
        let word = self.max_heap.load(Ordering::Relaxed);
        crate::process::MaxHeap {
            size: word >> MAX_HEAP_FLAG_BITS,
            kill: word & MAX_HEAP_KILL != 0,
            log: word & MAX_HEAP_LOG != 0,
            include_shared_binaries: word & MAX_HEAP_INCLUDE_SHARED_BINARIES != 0,
        }
    }

    fn set_max_heap(&self, limit: crate::process::MaxHeap) {
        let size = limit.size.min(u64::MAX >> MAX_HEAP_FLAG_BITS);
        let word = (size << MAX_HEAP_FLAG_BITS)
            | if limit.kill { MAX_HEAP_KILL } else { 0 }
            | if limit.log { MAX_HEAP_LOG } else { 0 }
            | if limit.include_shared_binaries {
                MAX_HEAP_INCLUDE_SHARED_BINARIES
            } else {
                0
            };
        self.max_heap.store(word, Ordering::Relaxed);
    }
}

/// GC defaults of `runtime`; an evaluation without a runtime shares one boot-time set.
pub(crate) fn gc_defaults(runtime: Option<&crate::process::Runtime>) -> &GcDefaults {
    static UNATTACHED: OnceLock<GcDefaults> = OnceLock::new();
    match runtime {
        Some(runtime) => &runtime.gc_defaults,
        None => UNATTACHED.get_or_init(GcDefaults::boot),
    }
}

pub(crate) fn multi_scheduling_blocked(process: &Process) -> bool {
    multi_scheduling_state(process) != "enabled"
}

fn multi_scheduling_state(process: &Process) -> &'static str {
    match process.runtime.as_ref() {
        Some(runtime) => runtime
            .scheduler()
            .map_or("enabled", |scheduler| scheduler.multi_scheduling_state()),
        None => "enabled",
    }
}

fn multi_scheduling_blockers(process: &mut Process, normal: bool) -> Result<Term, VmError> {
    let scheduler = process
        .runtime
        .as_ref()
        .and_then(|runtime| runtime.scheduler().ok().cloned());
    let Some(scheduler) = scheduler else {
        return Ok(Term::NIL);
    };
    scheduler.with_multi_scheduling_blockers(normal, |max_entries, pids| {
        if max_entries == 0 {
            return Ok(Term::NIL);
        }
        let mut reservation =
            HeapReservation::new(&mut process.heap, 2 * max_entries).map_err(|_| badarg())?;
        let mut list = Term::NIL;
        for pid in pids {
            let pid = pid.to_term().ok_or_else(badarg)?;
            list = TermBuilder::new(&mut reservation)
                .cons(pid, list)
                .map_err(|_| badarg())?;
        }
        Ok(list)
    })
}

pub(crate) fn normalize_spawn_heap_minimum(
    runtime: Option<&crate::process::Runtime>,
    requested: Option<usize>,
    binary: bool,
) -> usize {
    let defaults = gc_defaults(runtime);
    let minimum = if binary {
        defaults.min_bin_vheap_size()
    } else {
        defaults.min_heap_size()
    } as usize;
    match requested {
        Some(size) if size > minimum => arinsal_term::normalize_heap_minimum(size, minimum),
        _ => minimum,
    }
}

/// `erlang:system_info(schedulers)` at boot: the scheduler count `driver_system_info` reports.
pub(crate) fn schedulers_total() -> usize {
    SystemFlags::boot().schedulers_total
}

impl SystemFlags {
    /// Values a runtime boots with, from the command line and the environment.
    pub(crate) fn boot() -> Self {
        static BOOT: OnceLock<SystemFlags> = OnceLock::new();
        BOOT.get_or_init(|| {
            let (cpus, cpus_online) = logical_processors();
            let emulator = arinsal_args::active_emulator_flags();
            let (
                schedulers_total,
                schedulers_online,
                dirty_cpu_total,
                dirty_cpu_online,
                dirty_io_total,
            ) = boot_scheduler_counts_from(cpus, cpus_online, &emulator);
            SystemFlags {
                // Port of erts/emulator/beam/erl_init.c:1162-1163 (+A zero clamp), OTP-29.1.1.
                thread_pool_size: emulator.async_threads.unwrap_or(1).max(1) as usize,
                schedulers_online,
                schedulers_total,
                dirty_cpu_online,
                dirty_cpu_total,
                dirty_io_total,
                trace_word: 0,
                outstanding: (cpus as u64).saturating_mul(2),
            }
        })
        .clone()
    }
}

/// erts keeps these flags in the emulator's globals; every runtime is a separate emulator
/// here, and several runtimes can share one OS process.
fn with_flags<T>(process: &Process, body: impl FnOnce(&mut SystemFlags) -> T) -> T {
    with_runtime_flags(process.runtime, body)
}

/// A snapshot of the flags for code that allocates on `process` while reading them.
fn read_flags<T>(process: &mut Process, body: impl FnOnce(&mut Process, &SystemFlags) -> T) -> T {
    let flags = with_flags(process, |flags| flags.clone());
    body(process, &flags)
}

/// Flags of `runtime`; an unscheduled evaluation without a runtime sees the boot values
/// and its changes are dropped.
pub(crate) fn with_runtime_flags<T>(
    runtime: Option<&crate::process::Runtime>,
    body: impl FnOnce(&mut SystemFlags) -> T,
) -> T {
    match runtime {
        Some(runtime) => body(&mut runtime.system_flags.lock().expect("system flags")),
        None => body(&mut SystemFlags::boot()),
    }
}

/// Dirty CPU total and online, and dirty I/O scheduler counts chosen at boot.
pub(crate) fn dirty_scheduler_defaults(runtime: &crate::process::Runtime) -> (usize, usize, usize) {
    with_runtime_flags(Some(runtime), |flags| {
        (
            flags.dirty_cpu_total,
            flags.dirty_cpu_online,
            flags.dirty_io_total,
        )
    })
}

pub(crate) fn scheduler_online_default(runtime: &crate::process::Runtime) -> usize {
    with_runtime_flags(Some(runtime), |flags| flags.schedulers_online)
}

#[cfg(test)]
fn boot_scheduler_counts(cpus: usize) -> (usize, usize, usize, usize, usize) {
    boot_scheduler_counts_from(cpus, cpus, &arinsal_args::EmulatorFlags::default())
}

// Port of erts/emulator/beam/erl_init.c:851-867, 951-1140, 1193-1210, OTP-29.1.1.
fn boot_scheduler_counts_from(
    cpus: usize,
    cpus_online: usize,
    emulator: &arinsal_args::EmulatorFlags,
) -> (usize, usize, usize, usize, usize) {
    let schedulers =
        arinsal_args::resolve_scheduler_count_online(emulator.schedulers, cpus, cpus_online)
            .unwrap_or((cpus, cpus_online));
    let dirty_cpu = arinsal_args::resolve_scheduler_count_online(
        emulator.dirty_cpu_schedulers,
        cpus,
        cpus_online,
    )
    .unwrap_or((cpus, cpus_online));
    // Port of erts/emulator/beam/erl_init.c:867 (dirty_io_scheds = 10), OTP-29.1.1.
    let dirty_io = emulator
        .dirty_io_schedulers
        .map_or(10, |count| count as usize);
    let schedulers = (
        schedulers.0.max(1),
        schedulers.1.clamp(1, schedulers.0.max(1)),
    );
    // Port of erts/emulator/beam/erl_init.c:1193-1200, OTP-29.1.1: dirty CPU schedulers
    // never outnumber the normal schedulers.
    let dirty_total = dirty_cpu.0.clamp(1, schedulers.0);
    let dirty_cpu = (
        dirty_total,
        dirty_cpu.1.clamp(1, dirty_total).min(schedulers.1),
    );
    (
        schedulers.0,
        schedulers.1,
        dirty_cpu.0,
        dirty_cpu.1,
        dirty_io.max(1),
    )
}

#[cfg(test)]
fn parse_scheduler_pair(value: &str, cpus: usize) -> Option<(usize, usize)> {
    let (total, online) = value
        .split_once(':')
        .map_or((value, None), |(a, b)| (a, Some(b)));
    arinsal_args::resolve_scheduler_count(
        Some(arinsal_args::SchedulerCount {
            total: total.parse().ok()?,
            online: online.map(str::parse).transpose().ok()?,
        }),
        cpus,
    )
}

fn multi_scheduling(process: &mut Process, value: Term) -> Result<Term, VmError> {
    // Port of erts/emulator/beam/bif.c:4976-5010 (system_flag_2) and
    // erl_process.c:8484-8665 (erts_block_multi_scheduling), OTP-29.1.1.
    let (on, normal) = match atom_name(value) {
        Some("block") => (true, false),
        Some("unblock") => (false, false),
        Some("block_normal") => (true, true),
        Some("unblock_normal") => (false, true),
        _ => return Err(badarg()),
    };
    let Some(runtime) = process.runtime else {
        return Ok(crate::atom_cache::put("enabled"));
    };
    let scheduler = runtime
        .scheduler()
        .map_err(|_| VmError::Unsupported("system_flag(multi_scheduling): no scheduler".into()))?;
    let pid = process.self_pid().ok_or_else(badarg)?;
    if on {
        // erts suspends the caller before taking `schdlr_sspnd.mtx` to avoid a resume/suspend race.
        crate::suspend::suspend_self(process);
        // Port of erts/emulator/beam/erl_process.c:8526-8549 (`p->flags |= have_blckd_flg`).
        process.heap.set_flag(
            if normal {
                pflags::F_HAVE_BLCKD_NMSCHED
            } else {
                pflags::F_HAVE_BLCKD_MSCHED
            },
            true,
        );
    }
    let result = scheduler.block_multi_scheduling(pid, on, normal, false);
    match result {
        arinsal_sched::SchedulerSuspendResult::DoneMschedBlocked => {
            if on {
                crate::suspend::resume_self(process);
            } else if !scheduler.multi_scheduling_block_type_ongoing(normal) {
                clear_multi_scheduling_flag(process, normal);
            }
            Ok(crate::atom_cache::put("blocked"))
        }
        arinsal_sched::SchedulerSuspendResult::DoneNmschedBlocked => {
            if on {
                crate::suspend::resume_self(process);
            } else if !scheduler.multi_scheduling_block_type_ongoing(normal) {
                clear_multi_scheduling_flag(process, normal);
            }
            Ok(crate::atom_cache::put("blocked_normal"))
        }
        arinsal_sched::SchedulerSuspendResult::YieldDoneMschedBlocked => {
            crate::bif_traps::vbump_all_reds(process);
            Err(VmError::TrapExport(crate::ExportTrap::new(
                bif_return_trap_export(),
                vec![
                    crate::atom_cache::put("blocked"),
                    crate::atom_cache::put("multi_scheduling"),
                ],
            )))
        }
        arinsal_sched::SchedulerSuspendResult::YieldDoneNmschedBlocked => {
            crate::bif_traps::vbump_all_reds(process);
            Err(VmError::TrapExport(crate::ExportTrap::new(
                bif_return_trap_export(),
                vec![
                    crate::atom_cache::put("blocked_normal"),
                    crate::atom_cache::put("multi_scheduling"),
                ],
            )))
        }
        arinsal_sched::SchedulerSuspendResult::Done => {
            if on {
                crate::suspend::resume_self(process);
            } else {
                clear_multi_scheduling_flag(process, normal);
            }
            Ok(crate::atom_cache::put("enabled"))
        }
        arinsal_sched::SchedulerSuspendResult::YieldRestart => {
            crate::bif_traps::vbump_all_reds(process);
            Err(VmError::TrapExport(crate::ExportTrap::new(
                crate::bif_table::trap_export(crate::bif_table::BIF_ERLANG_SYSTEM_FLAG_2),
                vec![crate::atom_cache::put("multi_scheduling"), value],
            )))
        }
        arinsal_sched::SchedulerSuspendResult::YieldDone => {
            crate::bif_traps::vbump_all_reds(process);
            Err(VmError::TrapExport(crate::ExportTrap::new(
                bif_return_trap_export(),
                vec![
                    crate::atom_cache::put("enabled"),
                    crate::atom_cache::put("multi_scheduling"),
                ],
            )))
        }
        arinsal_sched::SchedulerSuspendResult::Invalid => {
            if on {
                crate::suspend::resume_self(process);
                clear_multi_scheduling_flag(process, normal);
            }
            Err(badarg())
        }
    }
}

fn clear_multi_scheduling_flag(process: &mut Process, normal: bool) {
    // Port of erts/emulator/beam/erl_process.c:8620 (`p->flags &= ~have_blckd_flg` when
    // the matching block lists are empty).
    process.heap.set_flag(
        if normal {
            pflags::F_HAVE_BLCKD_NMSCHED
        } else {
            pflags::F_HAVE_BLCKD_MSCHED
        },
        false,
    );
}

/// Release every multi-scheduling block `process` still holds.
///
/// Port of erts/emulator/beam/erl_process.c:14318-14353 (erts_continue_exit_process,
/// ERTS_CONTINUE_EXIT_BLCKD_MSHED / _NMSHED), OTP-29.1.1.
pub(crate) fn release_multi_scheduling_blocks(process: &mut Process) {
    let full = process.heap.has_flag(pflags::F_HAVE_BLCKD_MSCHED);
    let normal = process.heap.has_flag(pflags::F_HAVE_BLCKD_NMSCHED);
    if !full && !normal {
        return;
    }
    let Some(pid) = process.self_pid() else {
        return;
    };
    let Some(runtime) = process.runtime.as_ref() else {
        return;
    };
    let Ok(scheduler) = runtime.scheduler() else {
        return;
    };
    if full {
        let _ = scheduler.block_multi_scheduling(pid, false, false, true);
        process.heap.set_flag(pflags::F_HAVE_BLCKD_MSCHED, false);
    }
    if normal {
        let _ = scheduler.block_multi_scheduling(pid, false, true, true);
        process.heap.set_flag(pflags::F_HAVE_BLCKD_NMSCHED, false);
    }
}

fn schedulers_online(process: &Process, value: Term, dirty: bool) -> Result<Term, VmError> {
    // Port of erts/emulator/beam/erl_process.c:8228 (erts_set_schedulers_online), OTP-29.1.1.
    let requested = value.as_small().ok_or_else(badarg)?;
    with_flags(process, |flags| {
        // Port of erts/emulator/beam/bif.c:5015 and :5178
        // (system_flag_2 scheduler controls), OTP-29.1.1.
        // Normal schedulers bound the number of dirty CPU schedulers online.
        let previous = if dirty {
            if requested < 1
                || requested as usize > flags.dirty_cpu_total
                || requested as usize > flags.schedulers_online
            {
                return Err(badarg());
            }
            let previous = flags.dirty_cpu_online;
            flags.dirty_cpu_online = requested as usize;
            previous
        } else {
            if requested < 1 || requested as usize > flags.schedulers_total {
                return Err(badarg());
            }
            let previous = flags.schedulers_online;
            // A full stats snapshot rendezvouses with every worker. Calling it
            // from a running worker waits on that same worker forever; the
            // scheduler setter validates its configured capacity directly.
            if requested as usize != previous
                && let Some(scheduler) = process
                    .runtime
                    .as_ref()
                    .and_then(|runtime| runtime.scheduler().ok())
                && !scheduler
                    .set_online_schedulers((requested as usize).min(scheduler.worker_count()))
            {
                return Err(badarg());
            }
            // Port of erts/emulator/beam/erl_process.c:8316-8321
            // (erts_set_schedulers_online), OTP-29.1.1: dirty CPU schedulers
            // online follow the normal-scheduler change proportionally.
            let total_pct = flags.dirty_cpu_total * 100 / flags.schedulers_total;
            let onln_pct = requested as usize * total_pct / previous;
            flags.dirty_cpu_online = (flags.dirty_cpu_online * onln_pct / 100).max(1);
            flags.schedulers_online = requested as usize;
            previous
        };
        // Port of erts/emulator/beam/erl_process.c:7266 (dirty CPU schedulers online), OTP-29.1.1.
        if let Some(scheduler) = process
            .runtime
            .as_ref()
            .and_then(|runtime| runtime.scheduler().ok())
        {
            scheduler.set_dirty_cpu_online(flags.dirty_cpu_online);
            if !dirty && multi_scheduling_blocked(process) {
                // Port of erts/emulator/beam/erl_process.c:8316-8321
                // (`erts_set_schedulers_online`), OTP-29.1.1: scheduler 1 stays online and is
                // the blocking scheduler.
                scheduler.set_scheduling_blocked(true, Some(0));
            }
        }
        Term::small(previous as i64).ok_or_else(badarg)
    })
}

fn fullsweep_after(process: &Process, value: Term) -> Result<Term, VmError> {
    let requested = value.as_small().filter(|n| *n >= 0).ok_or_else(badarg)?;
    let stored = u16::try_from(requested).unwrap_or(u16::MAX);
    let previous = gc_defaults(process.runtime)
        .max_gen_gcs
        .swap(u32::from(stored), Ordering::Relaxed);
    Ok(Term::small(i64::from(previous)).unwrap())
}

fn heap_minimum(process: &Process, value: Term, heap: bool) -> Result<Term, VmError> {
    let requested = value.as_small().filter(|n| *n >= 0).ok_or_else(badarg)?;
    let requested = usize::try_from(requested).unwrap_or(usize::MAX);
    let rounded = arinsal_term::erts_next_heap_size(requested, 0) as i64;
    let defaults = gc_defaults(process.runtime);
    let slot = if heap {
        &defaults.min_heap_size
    } else {
        &defaults.min_bin_vheap_size
    };
    let previous = slot.swap(rounded, Ordering::Relaxed);
    Term::small(previous).ok_or_else(badarg)
}

fn backtrace_depth(value: Term) -> Result<Term, VmError> {
    let requested = value.as_small().filter(|n| *n >= 0).ok_or_else(badarg)?;
    let requested = (requested as usize).min(64);
    let previous = crate::erl_init::set_erts_backtrace_depth(requested);
    Term::small(previous as i64).ok_or_else(badarg)
}

fn trace_control_word(process: &Process, value: Term) -> Result<Term, VmError> {
    let requested = value
        .as_small()
        .filter(|value| (0..=i64::from(u32::MAX)).contains(value))
        .ok_or_else(badarg)?;
    with_flags(process, |flags| {
        let previous = flags.trace_word;
        flags.trace_word = requested;
        Term::small(previous).ok_or_else(badarg)
    })
}

pub(crate) fn trace_control_word_value(process: &Process) -> i64 {
    with_flags(process, |flags| flags.trace_word)
}

pub(crate) fn set_trace_control_word_value(process: &Process, value: i64) {
    with_flags(process, |flags| flags.trace_word = value);
}

fn outstanding_limit(process: &Process, value: Term) -> Result<Term, VmError> {
    let requested = value.as_small().filter(|n| *n > 0).ok_or_else(badarg)?;
    with_flags(process, |flags| {
        let previous = flags.outstanding;
        flags.outstanding = requested as u64;
        Term::small(i64::try_from(previous).unwrap_or(i64::MAX)).ok_or_else(badarg)
    })
}

// Port of erts/emulator/beam/bif.c:5258-5271 (system_flag_2), OTP-29.1.1.
fn scheduling_statistics(
    esdp: &arinsal_sched::ErtsSchedulerData<crate::Process>,
    value: Term,
) -> Result<Term, VmError> {
    let action = atom_name(value)
        .filter(|value| matches!(*value, "enable" | "disable" | "clear"))
        .ok_or_else(badarg)?;
    if matches!(action, "enable" | "disable") {
        esdp.with_thread_progress_blocked(|| arinsal_sched::sched_stat::modify(action));
    } else {
        arinsal_sched::sched_stat::modify(action);
    }
    Ok(Term::atom(arinsal_term::atoms::TRUE))
}

// Port of erts/emulator/beam/erl_process.c:11977-12008 (erts_sched_stat_term), OTP-29.1.1.
fn scheduling_statistics_term(process: &mut Process, total: bool) -> Result<Term, VmError> {
    let names = [
        "process_max",
        "process_high",
        "process_normal",
        "process_low",
        "port",
    ];
    let stats = arinsal_sched::sched_stat::snapshot(total);
    let mut rows = Vec::with_capacity(names.len());
    for (name, (executed, migrated)) in names.into_iter().zip(stats) {
        let executed = non_neg(process, executed)?;
        let migrated = non_neg(process, migrated)?;
        rows.push(tuple(
            process,
            &[crate::atom_cache::put(name), executed, migrated],
        )?);
    }
    cons_list(process, &rows)
}

fn max_heap_flag(process: &mut Process, value: Term) -> Result<Term, VmError> {
    let parsed = parse_system_max_heap(process, value)?;
    let defaults = gc_defaults(process.runtime);
    if parsed.size < defaults.min_heap_size() as u64 && parsed.size != 0 {
        return Err(badarg());
    }
    let previous = defaults.max_heap();
    defaults.set_max_heap(parsed);
    max_heap_map(process, previous)
}

/// The current system-wide max_heap_size flags: erts parses every max_heap_size value starting from them
/// (erts/emulator/beam/erl_process.c erts_max_heap_size: `*max_heap_flags = H_MAX_FLAGS`), OTP-29.1.1.
pub(crate) fn system_max_heap(
    runtime: Option<&crate::process::Runtime>,
) -> crate::process::MaxHeap {
    gc_defaults(runtime).max_heap()
}

fn parse_system_max_heap(
    process: &Process,
    value: Term,
) -> Result<crate::process::MaxHeap, VmError> {
    let mut limit = crate::process::MaxHeap {
        size: 0,
        ..system_max_heap(process.runtime)
    };
    if let Some(size) = value.as_small() {
        if size < 0 {
            return Err(badarg());
        }
        limit.size = size as u64;
        return Ok(limit);
    }
    if value.classify() != TermKind::Map {
        return Err(badarg());
    }
    // SAFETY: The flag map stays rooted in the caller's registers.
    let map = unsafe { value.flatmap_ref() }.ok_or_else(badarg)?;
    let size = map
        .get(Term::atom(arinsal_term::atoms::SIZE))
        .and_then(|term| term.as_small())
        .filter(|size| *size >= 0)
        .ok_or_else(badarg)?;
    limit.size = size as u64;
    let boolean = |key: &str| -> Result<Option<bool>, VmError> {
        match map.get(crate::atom_cache::put(key)) {
            None => Ok(None),
            Some(term) if term == Term::atom(arinsal_term::atoms::TRUE) => Ok(Some(true)),
            Some(term) if term == Term::atom(arinsal_term::atoms::FALSE) => Ok(Some(false)),
            Some(_) => Err(badarg()),
        }
    };
    if let Some(kill) = boolean("kill")? {
        limit.kill = kill;
    }
    if let Some(log) = boolean("error_logger")? {
        limit.log = log;
    }
    if let Some(include) = boolean("include_shared_binaries")? {
        limit.include_shared_binaries = include;
    }
    Ok(limit)
}

fn max_heap_map(process: &mut Process, limit: crate::process::MaxHeap) -> Result<Term, VmError> {
    let size = Term::small(i64::try_from(limit.size).map_err(|_| badarg())?).ok_or_else(badarg)?;
    let pairs = [
        (
            Term::atom(arinsal_term::atoms::ERROR_LOGGER),
            Term::atom(if limit.log {
                arinsal_term::atoms::TRUE
            } else {
                arinsal_term::atoms::FALSE
            }),
        ),
        (
            Term::atom(arinsal_term::atoms::INCLUDE_SHARED_BINARIES),
            Term::atom(if limit.include_shared_binaries {
                arinsal_term::atoms::TRUE
            } else {
                arinsal_term::atoms::FALSE
            }),
        ),
        (
            Term::atom(arinsal_term::atoms::KILL),
            Term::atom(if limit.kill {
                arinsal_term::atoms::TRUE
            } else {
                arinsal_term::atoms::FALSE
            }),
        ),
        (Term::atom(arinsal_term::atoms::SIZE), size),
    ];
    let mut heap = arinsal_bifs::ProcessHeapHandle(&mut process.heap);
    TermBuilder::new(&mut heap)
        .flatmap_from_pairs(&pairs)
        .map_err(|error| VmError::Unsupported(format!("max_heap_size map: {error:?}")))
}

/// `static erts_atomic32_t msacc` in bif.c: the BIF-visible previous enable/disable.
// Port of erts/emulator/beam/bif.c:77, OTP-29.1.1.
static MSACC: AtomicI32 = AtomicI32::new(0);

// Port of erts/emulator/beam/bif.c:5226 (am_microstate_accounting) and
// erl_msacc.c:341 (erts_msacc_request), OTP-29.1.1.
fn set_microstate(
    process: &mut Process,
    ctx: &mut RunCtx<'_, crate::Process>,
    value: Term,
) -> Result<Term, VmError> {
    let action = match atom_name(value) {
        Some("true") => arinsal_sched::MsAccAction::Enable,
        Some("false") => arinsal_sched::MsAccAction::Disable,
        Some("reset") => arinsal_sched::MsAccAction::Reset,
        _ => return Err(badarg()),
    };
    crate::check_io::ensure_msacc_thread();
    let previous = if action == arinsal_sched::MsAccAction::Reset {
        MSACC.load(Ordering::Relaxed)
    } else {
        // ERTS_MSACC_ENABLE = 1, ERTS_MSACC_DISABLE = 0 (erl_msacc.h).
        MSACC.swap(
            if action == arinsal_sched::MsAccAction::Enable {
                1
            } else {
                0
            },
            Ordering::Relaxed,
        )
    };
    let previous_atom = Term::atom(if previous != 0 {
        arinsal_term::atoms::TRUE
    } else {
        arinsal_term::atoms::FALSE
    });
    let reference = msacc_reference(process);
    let owned_reference = arinsal_term::to_owned(reference)
        .map_err(|error| VmError::Unsupported(format!("msacc reference: {error:?}")))?;
    let reply_reference = owned_reference.clone();
    let Some(threads) = ctx.erts_msacc_request(action, move || {
        crate::process::Message::from_owned(&reply_reference)
            .expect("microstate request reference fits in a message")
    }) else {
        return Ok(previous_atom);
    };
    Err(VmError::TrapExport(crate::ExportTrap::new(
        await_microstate_modifications_export(),
        vec![
            reference,
            previous_atom,
            small(i64::try_from(threads).unwrap_or(i64::MAX)),
        ],
    )))
}

fn rewrite_roots(
    process: &mut Process,
    live_x: usize,
    areas: &[RetiredArea],
) -> Result<u32, VmError> {
    let mut copied = 0_u32;
    let mut shared_copy = SharedCopyCache::default();
    let mut frag_index = FragmentIndex::default();
    let live = live_x.min(process.x.len());
    for index in 0..live {
        let term = process.x[index];
        let (term, did) = rewrite_root(process, term, areas, &mut shared_copy, &mut frag_index)?;
        process.x[index] = term;
        copied += u32::from(did);
    }
    let depth = process.heap.stack_words();
    for index in 0..depth {
        let Some(term) = process.heap.stack_get(index) else {
            continue;
        };
        let (term, did) = rewrite_root(process, term, areas, &mut shared_copy, &mut frag_index)?;
        process.heap.stack_set(index, term);
        copied += u32::from(did);
    }
    if let Some(dictionary) = process.dictionary.as_ref() {
        let entries = dictionary.entries().collect::<Vec<_>>();
        let mut rewritten = Vec::with_capacity(entries.len());
        for (key, value) in entries {
            let (key, key_copied) =
                rewrite_root(process, key, areas, &mut shared_copy, &mut frag_index)?;
            let (value, value_copied) =
                rewrite_root(process, value, areas, &mut shared_copy, &mut frag_index)?;
            rewritten.push((key, value));
            copied += u32::from(key_copied) + u32::from(value_copied);
        }
        if let Some(dictionary) = process.dictionary.as_mut() {
            dictionary.assign_entries(&rewritten);
        }
    }
    if let Some(result) = process
        .cold
        .as_ref()
        .and_then(|cold| cold.persistent_get_all.as_ref())
        .map(|state| state.result)
    {
        let (updated, did) =
            rewrite_root(process, result, areas, &mut shared_copy, &mut frag_index)?;
        process
            .cold_mut()
            .persistent_get_all
            .as_mut()
            .expect("persistent get/0 continuation remains live")
            .result = updated;
        copied += u32::from(did);
    }
    // Off-heap message fragments remain owned by the queue and are not roots.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c:8460 (off-heap queue GC handling), OTP-29.1.1.
    let (indices, mut inbox) = process.inbox.gc_root_snapshot();
    for term in &mut inbox {
        let (updated, did) =
            rewrite_root(process, *term, areas, &mut shared_copy, &mut frag_index)?;
        *term = updated;
        copied += u32::from(did);
    }
    process.inbox.update_gc_roots(&indices, &inbox);
    Ok(copied)
}

fn rewrite_root(
    process: &mut Process,
    term: Term,
    areas: &[RetiredArea],
    shared_copy: &mut SharedCopyCache,
    index: &mut FragmentIndex,
) -> Result<(Term, bool), VmError> {
    if !references_retired(process, term, areas, index) {
        return Ok((term, false));
    }
    let mut heap = arinsal_bifs::ProcessHeapHandle(&mut process.heap);
    let copied = copy_term_preserving_sharing_with_cache(term, &mut heap, shared_copy)
        .map_err(|error| VmError::Unsupported(format!("literal copy {error:?}")))?;
    Ok((copied, true))
}

fn references_retired(
    process: &Process,
    term: Term,
    areas: &[RetiredArea],
    index: &mut FragmentIndex,
) -> bool {
    references_retired_from_roots(process, std::iter::once(term), areas, index)
}

fn references_retired_from_roots(
    process: &Process,
    roots: impl IntoIterator<Item = Term>,
    areas: &[RetiredArea],
    index: &mut FragmentIndex,
) -> bool {
    let mut stack = roots.into_iter().collect::<Vec<_>>();
    let mut seen = HashSet::new();
    while let Some(term) = stack.pop() {
        if !term.is_pointer() {
            continue;
        }
        // SAFETY: a pointer term addresses an aligned heap word while the process is stopped.
        let addr = unsafe { term.raw_ptr() as usize };
        if !seen.insert(addr) {
            continue;
        }
        if areas.iter().any(|area| area.contains(term)) {
            return true;
        }
        if !process.heap.owns_term_indexed(term, index) {
            continue;
        }
        push_children(term, &mut stack);
    }
    false
}

/// Rebuild a tagged word stored inside a live boxed object.
fn term_word(word: u64) -> Term {
    // SAFETY: `Term` is a single-field tuple struct over the heap word.
    unsafe { std::mem::transmute(word) }
}

fn push_children(term: Term, out: &mut Vec<Term>) {
    if term.classify() == TermKind::List {
        // SAFETY: list classification means a live cons cell on a stable heap.
        if let Some((head, tail)) = unsafe { term.cons_ref() } {
            out.push(head);
            out.push(tail);
        }
        return;
    }
    let Some(header) = term.header() else {
        return;
    };
    let tag = header & 63;
    // SAFETY: header() only succeeds for a live boxed term.
    let ptr = unsafe { term.raw_ptr() };
    match tag {
        ARITY => {
            // SAFETY: the arity header describes this live tuple.
            if let Some(tuple) = unsafe { term.tuple_ref() } {
                out.extend(tuple.iter());
            }
        }
        MAP => {
            // SAFETY: boxed_object_words requires this live map header.
            let words = unsafe { arinsal_term::boxed_object_words(header, ptr) };
            let start = if (header >> 6) & 3 == 1 { 1 } else { 2 };
            for index in start..words {
                // SAFETY: the child range is inside this initialized map.
                let child = term_word(unsafe { *ptr.add(index) });
                if child.is_pointer() {
                    out.push(child);
                }
            }
        }
        SUB_BITS => {
            // SAFETY: SUB_BITS word four is its original term.
            out.push(term_word(unsafe { *ptr.add(4) }));
        }
        FUN => {
            // SAFETY: the fun view is valid while the process heap is stable.
            if let Some(fun) = unsafe { term.fun_ref() } {
                let mut index = 0;
                while let Some(value) = fun.free(index) {
                    out.push(value);
                    index += 1;
                }
            }
        }
        RECORD => {
            // SAFETY: the record view is valid while the process heap is stable.
            if let Some(record) = unsafe { term.record_ref() } {
                for index in 0..record.len() {
                    if let Some(value) = record.value(index) {
                        out.push(value);
                    }
                }
            }
        }
        _ => {}
    }
}

// Port of erts/emulator/beam/erl_bif_info.c (statistics(reductions):
// erts_get_total_reductions plus erts_current_reductions of the caller), OTP-29.1.1.
fn reduction_total(
    process: &Process,
    esdp: Option<&arinsal_sched::ErtsSchedulerData<crate::Process>>,
) -> u64 {
    esdp.map_or(0, |esdp| {
        esdp.total_reductions() + current_reductions(process)
    })
}

fn since(total: u64, last: &AtomicU64) -> (u64, u64) {
    let previous = last.swap(total, Ordering::Relaxed);
    (total, total.saturating_sub(previous))
}

fn cpu_ns() -> u64 {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: clock_gettime writes the timespec we own and does not retain it.
    let rc = unsafe { libc::clock_gettime(libc::CLOCK_PROCESS_CPUTIME_ID, &mut ts) };
    if rc != 0 {
        return 0;
    }
    (ts.tv_sec as u64).saturating_mul(1_000_000_000) + ts.tv_nsec as u64
}

fn runtime_ms(flags: &StatisticsState) -> u64 {
    let now = cpu_ns();
    now.saturating_sub(flags.cpu_origin_ns) / 1_000_000
}

fn wall_ms(flags: &StatisticsState) -> u64 {
    u64::try_from(flags.wall_origin.elapsed().as_millis()).unwrap_or(u64::MAX)
}

fn logical_processors() -> (usize, usize) {
    arinsal_alloc::cpuinfo::default_schedulers()
}

fn scheduler_stats(
    process: &Process,
    esdp: Option<&arinsal_sched::ErtsSchedulerData<crate::Process>>,
) -> Option<arinsal_sched::SchedulerStats> {
    if let Some(esdp) = esdp {
        return Some(
            esdp.scheduler_stats(u32::try_from(current_reductions(process)).unwrap_or(u32::MAX)),
        );
    }
    process
        .runtime
        .as_ref()
        .and_then(|runtime| runtime.scheduler().ok())
        .map(|scheduler| scheduler.stats())
}

/// Active normal schedulers: all online ones unless multi scheduling is blocked.
// Port of erts/emulator/beam/erl_process.c:8130-8152 (erts_schedulers_state), OTP-29.1.1.
pub(crate) fn normal_schedulers_active(process: &Process) -> usize {
    let online = with_flags(process, |flags| flags.schedulers_online);
    if multi_scheduling_blocked(process) {
        1
    } else {
        online
    }
}

fn all_schedulers_state(process: &mut Process) -> Result<Term, VmError> {
    let (normal, online, dirty_cpu, dirty_io) = with_flags(process, |flags| {
        (
            flags.schedulers_total,
            flags.schedulers_online,
            flags.dirty_cpu_total,
            flags.dirty_io_total,
        )
    });
    let dirty_online = dirty_cpu_schedulers_online(process);
    // Port of erts/emulator/beam/erl_process.c:8130-8152 (`erts_schedulers_state`), OTP-29.1.1.
    // These are scheduler suspend counts, not workers currently executing tasks.
    let multi_scheduling = multi_scheduling_state(process);
    let any_blocked = multi_scheduling != "enabled";
    let blocked = multi_scheduling == "blocked";
    let active = if any_blocked { 1 } else { online };
    let dirty_cpu_active = if blocked { 0 } else { dirty_online };
    let dirty_io_active = if blocked { 0 } else { dirty_io };
    let mut states = Vec::with_capacity(3);
    states.push(scheduler_state_owned(
        "normal",
        [normal as u64, online as u64, active as u64],
    ));
    if dirty_cpu > 0 {
        states.push(scheduler_state_owned(
            "dirty_cpu",
            [
                dirty_cpu as u64,
                dirty_online as u64,
                dirty_cpu_active as u64,
            ],
        ));
    }
    if dirty_io > 0 {
        states.push(scheduler_state_owned(
            "dirty_io",
            [dirty_io as u64, dirty_io as u64, dirty_io_active as u64],
        ));
    }
    owned_system_info(
        process,
        arinsal_etf::OwnedTerm::List {
            elems: states,
            tail: Box::new(arinsal_etf::OwnedTerm::Nil),
        },
    )
}

/// Current dirty CPU schedulers online, as reported by `erts_schedulers_state`.
///
/// Port of erts/emulator/beam/erl_process.c:8147-8149, OTP-29.1.1: online system information
/// reads `curr_online`, which changes when each dirty scheduler reaches its suspend boundary.
fn dirty_cpu_schedulers_online(process: &Process) -> usize {
    process
        .runtime
        .as_ref()
        .and_then(|runtime| runtime.scheduler().ok())
        .map_or_else(
            || with_flags(process, |flags| flags.dirty_cpu_online),
            |scheduler| scheduler.dirty_cpu_schedulers_online(),
        )
}

fn scheduler_state_owned(kind: &str, [total, online, active]: [u64; 3]) -> arinsal_etf::OwnedTerm {
    use arinsal_etf::OwnedTerm as O;
    O::Tuple(vec![
        O::Atom(kind.to_owned()),
        O::Int(total as i64),
        O::Int(online as i64),
        O::Int(active as i64),
    ])
}

fn queue_counts(
    process: &Process,
    esdp: Option<&arinsal_sched::ErtsSchedulerData<crate::Process>>,
    active: bool,
    include_dirty_io: bool,
) -> Vec<u64> {
    // Port of erts/emulator/beam/erl_process.c:9281 (erts_run_queues_len), OTP-29.1.1.
    let schedulers = with_flags(process, |flags| flags.schedulers_total);
    // erts exposes one aggregated run queue for each dirty scheduler class.
    let slots = schedulers + 1 + usize::from(include_dirty_io);
    esdp.map(|esdp| esdp.erts_run_queues_len(active, include_dirty_io))
        .or_else(|| {
            process
                .runtime
                .as_ref()
                .and_then(|runtime| runtime.scheduler().ok())
                .map(|scheduler| scheduler.erts_run_queues_len(active, include_dirty_io))
        })
        .unwrap_or_else(|| vec![0; slots])
}

/// Active nanoseconds of the normal, then dirty CPU, then dirty I/O scheduler threads.
fn all_active_ns(stats: &arinsal_sched::SchedulerStats) -> Vec<u64> {
    let mut all = stats.active_ns.clone();
    all.extend_from_slice(&stats.dirty_active_ns[0]);
    all.extend_from_slice(&stats.dirty_active_ns[1]);
    all
}

fn scheduler_wall(
    process: &mut Process,
    esdp: Option<&arinsal_sched::ErtsSchedulerData<crate::Process>>,
    include_dirty_io: bool,
) -> Result<Term, VmError> {
    // Port of erts/emulator/beam/erl_process.c scheduler active/total time accounting, OTP-29.1.1.
    let base = runtime_state(process)
        .sched_wall
        .lock()
        .expect("scheduler wall time")
        .clone();
    let Some(base) = base else {
        return Ok(Term::atom(arinsal_term::atoms::UNDEFINED));
    };
    let total_us = u64::try_from(base.started.elapsed().as_micros()).unwrap_or(u64::MAX);
    let stats = scheduler_stats(process, esdp);
    let (schedulers, dirty_cpu, dirty_io) = with_flags(process, |flags| {
        (
            flags.schedulers_total,
            flags.dirty_cpu_total,
            flags.dirty_io_total,
        )
    });
    let now = stats.as_ref().map_or_else(Vec::new, all_active_ns);
    let normal_len = stats.as_ref().map_or(0, |stats| stats.active_ns.len());
    // Port of erts/emulator/beam/erl_process.c:3044 (erts_sched_wall_time_request): one entry
    // per normal scheduler, then per dirty CPU and, for `_all`, dirty I/O scheduler.
    let active_us = |index: usize| {
        now.get(index)
            .copied()
            .unwrap_or(0)
            .saturating_sub(base.active_ns.get(index).copied().unwrap_or(0))
            / 1_000
    };
    let mut entries = Vec::new();
    for id in 0..schedulers {
        entries.push(triple(process, (id + 1) as u64, active_us(id), total_us)?);
    }
    for id in 0..dirty_cpu {
        let active = active_us(normal_len + id);
        entries.push(triple(
            process,
            (schedulers + id + 1) as u64,
            active,
            total_us,
        )?);
    }
    if include_dirty_io {
        for id in 0..dirty_io {
            let active = active_us(normal_len + dirty_cpu + id);
            entries.push(triple(
                process,
                (schedulers + dirty_cpu + id + 1) as u64,
                active,
                total_us,
            )?);
        }
    }
    cons_list(process, &entries)
}

fn microstate(
    process: &mut Process,
    ctx: Option<&mut RunCtx<'_, crate::Process>>,
) -> Result<Term, VmError> {
    // Port of erts/emulator/beam/erl_msacc.c result layout, OTP-29.1.1.
    if let Some(ctx) = ctx {
        crate::check_io::ensure_msacc_thread();
        let reference = msacc_reference(process);
        let owned_reference = arinsal_term::to_owned(reference)
            .map_err(|error| VmError::Unsupported(format!("msacc reference: {error:?}")))?;
        let reply_reference = owned_reference.clone();
        let threads = ctx.erts_msacc_gather(move |snapshot| {
            let reply = arinsal_etf::OwnedTerm::tuple(vec![
                reply_reference.clone(),
                msacc_snapshot_owned(snapshot),
            ]);
            crate::process::Message::from_owned(&reply)
                .expect("microstate snapshot fits in a message")
        });
        return Err(VmError::TrapExport(crate::ExportTrap::new(
            gather_microstate_result_export(),
            vec![reference, small(i64::try_from(threads).unwrap_or(i64::MAX))],
        )));
    }
    Ok(Term::atom(arinsal_term::atoms::UNDEFINED))
}

fn msacc_reference(process: &mut Process) -> Term {
    Term::local_ref_with_process_heap(&mut process.heap, arinsal_sched::unique::next_ref_words)
}

fn msacc_snapshot_owned(snapshot: arinsal_sched::MsAccSnapshot) -> arinsal_etf::OwnedTerm {
    use arinsal_etf::OwnedTerm as O;

    let states = [
        "aux", "check_io", "emulator", "gc", "other", "port", "sleep",
    ];
    let counters = O::Map(
        states
            .into_iter()
            .zip(snapshot.counters)
            .map(|(state, value)| (O::atom(state), O::Int(value.min(i64::MAX as u64) as i64)))
            .collect(),
    );
    O::Map(vec![
        (O::atom("counters"), counters),
        (O::atom("id"), O::Int(snapshot.id)),
        (O::atom("type"), O::atom(&snapshot.thread_type)),
    ])
}

fn io_counters(process: &mut Process) -> Result<Term, VmError> {
    // Port byte totals stay zero until port read/write paths publish counters.
    let input = tagged(process, "input", 0)?;
    let output = tagged(process, "output", 0)?;
    tuple(process, &[input, output])
}

fn small(value: i64) -> Term {
    Term::small(value).unwrap_or(Term::NIL)
}

fn check_io_info(process: &mut Process) -> Result<Term, VmError> {
    // Port of erts_check_io_info in erts/emulator/sys/common/erl_check_io.c:2675,
    // OTP-29.1.1. The fallback and scheduler sets are part of OTP's Mac layout.
    #[cfg(target_os = "macos")]
    let entries = [
        (
            "select", "false", 13_536, "true", "false", "false", "true", 0, 2,
        ),
        (
            "kqueue", "kqueue", 56, "false", "false", "true", "false", 0, 1,
        ),
        (
            "kqueue", "kqueue", 65_592, "false", "false", "true", "false", 1, 1,
        ),
    ];
    // Linux layout of OTP 29.1.1 (poll fallback set, epoll set, epoll scheduler set).
    // Fallback `memory_size` is `erts_poll_info`: sizeof(ErtsPollSet) + grown arrays.
    #[cfg(not(target_os = "macos"))]
    let fallback_memory = crate::erl_poll::fallback_poll_memory_size();
    #[cfg(not(target_os = "macos"))]
    let entries = [
        (
            "poll",
            "false",
            fallback_memory,
            "true",
            "false",
            "false",
            "true",
            0,
            1,
        ),
        (
            "epoll", "epoll", 56u64, "false", "false", "true", "false", 0, 1,
        ),
        (
            "epoll", "epoll", 65_592u64, "false", "false", "true", "false", 1, 2,
        ),
    ];
    let mut sets = Vec::with_capacity(entries.len());
    // The scheduler pollset (second entry) exists only with `+IOs true`.
    let scheduler_polling = crate::check_io::sched_poll_enabled();
    for (
        index,
        (primary, kernel_poll, memory, lazy, batch, concurrent, fallback, poll_threads, set_size),
    ) in entries.into_iter().enumerate()
    {
        if index == 1 && !scheduler_polling {
            continue;
        }
        let properties = [
            ("name", crate::atom_cache::put("erts_poll")),
            ("primary", crate::atom_cache::put(primary)),
            ("kernel_poll", crate::atom_cache::put(kernel_poll)),
            ("memory_size", non_neg(process, memory)?),
            ("total_poll_set_size", small(set_size)),
            ("lazy_updates", crate::atom_cache::put(lazy)),
            ("pending_updates", small(0)),
            ("batch_updates", crate::atom_cache::put(batch)),
            ("concurrent_updates", crate::atom_cache::put(concurrent)),
            ("fallback", crate::atom_cache::put(fallback)),
            (
                "max_fds",
                non_neg(process, arinsal_alloc::cpuinfo::poll_max_fds() as u64)?,
            ),
            ("active_fds", small(0)),
            ("poll_threads", small(poll_threads)),
        ];
        let properties = properties
            .iter()
            .map(|(key, value)| tuple(process, &[crate::atom_cache::put(key), *value]))
            .collect::<Result<Vec<_>, _>>()?;
        sets.push(cons_list(process, &properties)?);
    }
    cons_list(process, &sets)
}

fn atom_name(term: Term) -> Option<&'static str> {
    global_atoms().text(term.as_atom()?)
}

pub(crate) fn non_neg(process: &mut Process, value: u64) -> Result<Term, VmError> {
    if let Ok(value) = i64::try_from(value)
        && let Some(term) = Term::small(value)
    {
        return Ok(term);
    }
    let mut heap = arinsal_bifs::ProcessHeapHandle(&mut process.heap);
    TermBuilder::new(&mut heap)
        .int_from_bigint(&num_bigint::BigInt::from(value))
        .map_err(|_| badarg())
}

fn pair(process: &mut Process, a: u64, b: u64) -> Result<Term, VmError> {
    let a = non_neg(process, a)?;
    let b = non_neg(process, b)?;
    tuple(process, &[a, b])
}

fn triple(process: &mut Process, a: u64, b: u64, c: u64) -> Result<Term, VmError> {
    let a = non_neg(process, a)?;
    let b = non_neg(process, b)?;
    let c = non_neg(process, c)?;
    tuple(process, &[a, b, c])
}

fn tagged(process: &mut Process, name: &str, value: u64) -> Result<Term, VmError> {
    let value = non_neg(process, value)?;
    tuple(process, &[crate::atom_cache::put(name), value])
}

fn tuple(process: &mut Process, terms: &[Term]) -> Result<Term, VmError> {
    let mut heap = arinsal_bifs::ProcessHeapHandle(&mut process.heap);
    TermBuilder::new(&mut heap)
        .tuple(terms)
        .map_err(|_| badarg())
}

fn cons_list(process: &mut Process, terms: &[Term]) -> Result<Term, VmError> {
    let mut list = Term::NIL;
    for term in terms.iter().rev() {
        let mut heap = arinsal_bifs::ProcessHeapHandle(&mut process.heap);
        list = TermBuilder::new(&mut heap)
            .cons(*term, list)
            .map_err(|_| badarg())?;
    }
    Ok(list)
}

fn int_list(process: &mut Process, values: &[u64]) -> Result<Term, VmError> {
    let mut terms = Vec::with_capacity(values.len());
    for value in values {
        terms.push(non_neg(process, *value)?);
    }
    cons_list(process, &terms)
}

fn int_tuple(process: &mut Process, values: &[u64]) -> Result<Term, VmError> {
    let mut terms = Vec::with_capacity(values.len());
    for value in values {
        terms.push(non_neg(process, *value)?);
    }
    tuple(process, &terms)
}

fn badarg() -> VmError {
    VmError::Trap(crate::exceptions::Trap::error(Term::atom(
        arinsal_term::atoms::BADARG,
    )))
}

#[cfg(test)]
mod tests {
    use super::*;
    use arinsal_difftest::{CallResult, RefErl};

    /// Tests that change or read the process-global scheduler flags run one
    /// at a time; the flags are shared by every test in this binary.
    static SCHEDULER_FLAGS: Mutex<()> = Mutex::new(());

    fn system_info_test_item(
        _vm: &crate::Vm,
        process: &mut Process,
        selector: Term,
    ) -> Option<Result<Term, VmError>> {
        Some(crate::natives::erl_bif_info::system_info_body(
            process, selector,
        ))
    }

    #[test]
    fn scheduler_startup_system_info_matches_otp_on_scheduler_path() {
        let _flags = SCHEDULER_FLAGS.lock().unwrap_or_else(|e| e.into_inner());
        arinsal_args::configure_scheduler_options(arinsal_args::ActiveSchedulerOptions::default());
        let Ok(reference) = RefErl::start() else {
            eprintln!("erl unavailable; skipping scheduler startup system_info differential test");
            return;
        };
        let beam = reference
            .compile_named(
                "scheduler_startup_info_probe",
                "-module(scheduler_startup_info_probe). -export([run/0]). run() -> {erlang:system_info(scheduler_bind_type), erlang:system_info(port_parallelism)}.",
                &[],
            )
            .unwrap();
        reference
            .load("scheduler_startup_info_probe", &beam)
            .unwrap();
        let expected = reference.call("scheduler_startup_info_probe", "run", &[]);
        let mut vm = crate::boot::test_node();
        vm.load_bytes(&beam).unwrap();
        let actual = vm
            .eval_scheduled("scheduler_startup_info_probe", "run", &[], 1)
            .unwrap_or_else(|error| panic!("scheduler startup system_info VM error: {error:?}"));
        assert_eq!(expected, CallResult::Ok(actual.term));
    }

    #[test]
    fn beam_jump_table_system_info_matches_otp() {
        let Ok(reference) = RefErl::start() else {
            eprintln!("erl unavailable; skipping BEAM jump-table differential test");
            return;
        };
        let beam = reference
            .compile_named(
                "beam_jump_table_probe",
                "-module(beam_jump_table_probe). -export([run/0]). run() -> erlang:system_info(beam_jump_table).",
                &[],
            )
            .unwrap();
        reference.load("beam_jump_table_probe", &beam).unwrap();
        let expected = reference.call("beam_jump_table_probe", "run", &[]);
        let mut vm = crate::boot::test_node();
        vm.load_bytes(&beam).unwrap();
        let actual = vm
            .eval_scheduled("beam_jump_table_probe", "run", &[], 1)
            .unwrap_or_else(|error| panic!("BEAM jump-table VM error: {error:?}"));
        assert_eq!(expected, CallResult::Ok(actual.term));
    }

    #[test]
    fn all_scheduler_state_matches_otp() {
        let _flags = SCHEDULER_FLAGS.lock().unwrap_or_else(|e| e.into_inner());
        let Ok(reference) = RefErl::start() else {
            eprintln!("erl unavailable; skipping all scheduler state differential test");
            return;
        };
        let beam = reference
            .compile_named(
                "all_scheduler_state_probe",
                "-module(all_scheduler_state_probe). -export([run/0]). run() -> erlang:system_info(all_schedulers_state).",
                &[],
            )
            .unwrap();
        reference.load("all_scheduler_state_probe", &beam).unwrap();
        let expected = reference.call("all_scheduler_state_probe", "run", &[]);
        let mut vm = crate::boot::test_node();
        vm.load_bytes(&beam).unwrap();
        let actual = vm
            .eval_scheduled("all_scheduler_state_probe", "run", &[], 10)
            .unwrap_or_else(|error| panic!("all scheduler state VM error: {error:?}"));
        assert_eq!(expected, CallResult::Ok(actual.term));
    }

    #[test]
    fn changing_online_scheduler_count_matches_otp() {
        let _flags = SCHEDULER_FLAGS.lock().unwrap_or_else(|e| e.into_inner());
        let Ok(reference) = RefErl::start() else {
            eprintln!("erl unavailable; skipping scheduler-count differential test");
            return;
        };
        let source = concat!(
            "-module(scheduler_count_probe). -export([run/0]).\n",
            "run() -> Previous=erlang:system_flag(schedulers_online,1), ",
            "Current=erlang:system_info(schedulers_online), ",
            "erlang:system_flag(schedulers_online,Previous), {Previous,Current}."
        );
        let beam = reference
            .compile_named("scheduler_count_probe", source, &[])
            .unwrap();
        reference.load("scheduler_count_probe", &beam).unwrap();
        let expected = reference.call("scheduler_count_probe", "run", &[]);
        let mut vm = crate::boot::test_node();
        vm.load_bytes(&beam).unwrap();
        let actual = vm
            .eval_scheduled("scheduler_count_probe", "run", &[], 10)
            .unwrap_or_else(|error| panic!("scheduler-count VM error: {error:?}"));
        assert_eq!(expected, CallResult::Ok(actual.term));
    }

    #[test]
    fn garbage_collect_result_matches_otp() {
        let Ok(reference) = RefErl::start() else {
            eprintln!("erl unavailable; skipping garbage_collect differential test");
            return;
        };
        for mode in ["major", "minor"] {
            let expected =
                reference.call("erts_internal", "garbage_collect", &[OwnedTerm::atom(mode)]);
            let mut process = Process::new();
            let term = Term::atom(global_atoms().intern(mode).unwrap());
            let mut regs = [crate::native_hooks::raw(term)];
            let raw = crate::natives::bif::erts_internal_garbage_collect_1(
                std::ptr::from_mut(&mut process).cast(),
                regs.as_mut_ptr(),
                0,
            );
            let actual = crate::native_hooks::from_raw(raw);
            assert_eq!(expected, CallResult::Ok(to_owned(actual).unwrap()));
        }
        let mut process = Process::new();
        let term = Term::atom(global_atoms().intern("other").unwrap());
        let mut regs = [crate::native_hooks::raw(term)];
        let raw = crate::natives::bif::erts_internal_garbage_collect_1(
            std::ptr::from_mut(&mut process).cast(),
            regs.as_mut_ptr(),
            0,
        );
        assert_eq!(raw, arinsal_term::THE_NON_VALUE);
        assert_eq!(process.heap.abi.exc.freason, arinsal_term::exc::EXC_BADARG);
    }

    #[test]
    fn debug_compiled_system_info_matches_otp() {
        let Ok(reference) = RefErl::start() else {
            eprintln!("erl unavailable; skipping system_info differential test");
            return;
        };
        let expected = reference.call(
            "erlang",
            "system_info",
            &[OwnedTerm::atom("debug_compiled")],
        );
        let selector = Term::atom(global_atoms().intern("debug_compiled").unwrap());
        let actual =
            system_info_test_item(&crate::boot::test_node(), &mut Process::new(), selector)
                .unwrap()
                .unwrap();
        assert_eq!(expected, CallResult::Ok(to_owned(actual).unwrap()));
    }

    #[test]
    fn ets_always_compress_system_info_matches_otp() {
        let Ok(reference) = RefErl::start() else {
            eprintln!("erl unavailable; skipping ETS compression system_info differential test");
            return;
        };
        let expected = reference.call(
            "erlang",
            "system_info",
            &[OwnedTerm::atom("ets_always_compress")],
        );
        let selector = Term::atom(global_atoms().intern("ets_always_compress").unwrap());
        let actual =
            system_info_test_item(&crate::boot::test_node(), &mut Process::new(), selector)
                .unwrap()
                .unwrap();
        assert_eq!(expected, CallResult::Ok(to_owned(actual).unwrap()));
    }

    #[test]
    fn max_integer_system_info_matches_otp() {
        let Ok(reference) = RefErl::start() else {
            eprintln!("erl unavailable; skipping max_integer differential test");
            return;
        };
        let expected = reference.call("erlang", "system_info", &[OwnedTerm::atom("max_integer")]);
        let selector = Term::atom(global_atoms().intern("max_integer").unwrap());
        let actual =
            system_info_test_item(&crate::boot::test_node(), &mut Process::new(), selector)
                .unwrap()
                .unwrap();
        assert_eq!(expected, CallResult::Ok(to_owned(actual).unwrap()));
    }

    #[test]
    fn check_io_info_matches_otp() {
        let Ok(reference) = RefErl::start() else {
            eprintln!("erl unavailable; skipping check_io info differential test");
            return;
        };
        let expected = reference.call("erlang", "system_info", &[OwnedTerm::atom("check_io")]);
        let selector = Term::atom(global_atoms().intern("check_io").unwrap());
        // The node first: erts initializes the persistent-term store with erl_init, before any
        // process exists.
        let node = crate::boot::test_node();
        let mut process = Process::new();
        let actual = system_info_test_item(&node, &mut process, selector)
            .unwrap()
            .unwrap();
        drop(node);
        let CallResult::Ok(expected) = expected else {
            panic!("OTP check_io system_info failed: {expected:?}");
        };
        let mut expected = expected;
        let mut actual = to_owned(actual).unwrap();
        normalize_check_io_counters(&mut expected);
        normalize_check_io_counters(&mut actual);
        assert_eq!(expected, actual);
    }

    #[test]
    fn cpu_quota_system_info_matches_otp() {
        let Ok(reference) = RefErl::start() else {
            eprintln!("erl unavailable; skipping CPU quota system_info differential test");
            return;
        };
        let expected = reference.call("erlang", "system_info", &[OwnedTerm::atom("cpu_quota")]);
        let selector = Term::atom(global_atoms().intern("cpu_quota").unwrap());
        let actual =
            system_info_test_item(&crate::boot::test_node(), &mut Process::new(), selector)
                .unwrap()
                .unwrap();
        similar_asserts::assert_eq!(expected, CallResult::Ok(to_owned(actual).unwrap()));
    }

    fn normalize_check_io_counters(term: &mut OwnedTerm) {
        match term {
            OwnedTerm::List { elems, tail } => {
                for elem in elems {
                    normalize_check_io_counters(elem);
                }
                normalize_check_io_counters(tail);
            }
            OwnedTerm::Tuple(elems) => {
                if elems.len() == 2
                    && matches!(
                        &elems[0],
                        OwnedTerm::Atom(key)
                            if matches!(
                                key.as_str(),
                                "total_poll_set_size"
                                    | "pending_updates"
                                    | "active_fds"
                                    | "poll_threads"
                            )
                    )
                {
                    elems[1] = OwnedTerm::Atom("volatile_counter".into());
                }
                for elem in elems {
                    normalize_check_io_counters(elem);
                }
            }
            _ => {}
        }
    }

    #[test]
    fn wordsize_and_ethread_info_system_selectors_match_otp() {
        let Ok(reference) = RefErl::start() else {
            eprintln!("erl unavailable; skipping system_info selector differential test");
            return;
        };
        for selector in [
            OwnedTerm::Tuple(vec![
                OwnedTerm::atom("wordsize"),
                OwnedTerm::atom("internal"),
            ]),
            OwnedTerm::Tuple(vec![
                OwnedTerm::atom("wordsize"),
                OwnedTerm::atom("external"),
            ]),
            OwnedTerm::atom("ethread_info"),
        ] {
            let expected = reference.call("erlang", "system_info", std::slice::from_ref(&selector));
            let mut heap = VecHeap::new();
            let selector_term = from_owned(&selector, &mut heap).unwrap();
            // erts initializes the persistent-term store with erl_init, before any process
            // exists; the node is built first so Process::new() sees the scheduler-sized store.
            let node = crate::boot::test_node();
            let mut process = Process::new();
            let actual = system_info_test_item(&node, &mut process, selector_term)
                .unwrap()
                .unwrap();
            drop(node);
            assert_eq!(expected, CallResult::Ok(to_owned(actual).unwrap()));
        }
    }

    #[test]
    fn display_string_empty_matches_otp() {
        let Ok(reference) = std::process::Command::new("erl")
            .args([
                "-noshell",
                "-eval",
                "io:format(\"~p~n\", [erlang:display_string(stderr, [])]), halt().",
            ])
            .output()
        else {
            eprintln!("erl unavailable; skipping display_string differential test");
            return;
        };
        assert!(reference.status.success());
        let mut process = Process::new();
        let mut regs = [
            crate::native_hooks::raw(Term::atom(global_atoms().intern("stderr").unwrap())),
            crate::native_hooks::raw(Term::NIL),
        ];
        let actual = display_string_2(
            std::ptr::from_mut(&mut process).cast(),
            regs.as_mut_ptr(),
            0,
        );
        similar_asserts::assert_eq!(reference.stdout, b"true\n");
        similar_asserts::assert_eq!(
            crate::native_hooks::from_raw(actual),
            Term::atom(arinsal_term::atoms::TRUE)
        );
    }
    use arinsal_etf::OwnedTerm;
    use arinsal_term::{VecHeap, from_owned, to_owned};

    #[test]
    fn sched_acct_scheduler_flag_parser_matches_otp_count_forms() {
        assert_eq!(parse_scheduler_pair("8:3", 10), Some((8, 3)));
        assert_eq!(parse_scheduler_pair("8", 10), Some((8, 8)));
        assert_eq!(parse_scheduler_pair("-1:-2", 10), Some((9, 8)));
        assert_eq!(parse_scheduler_pair("0:3", 10), Some((10, 3)));
        assert_eq!(boot_scheduler_counts(10), (10, 10, 10, 10, 10));
    }

    #[test]
    fn sched_acct_system_scheduler_facts_match_otp() {
        let _flags = SCHEDULER_FLAGS.lock().unwrap_or_else(|e| e.into_inner());
        let Ok(reference) = RefErl::start() else {
            eprintln!("erl unavailable; skipping scheduler facts differential test");
            return;
        };
        for selector in [
            "schedulers",
            "schedulers_online",
            "dirty_cpu_schedulers",
            "dirty_cpu_schedulers_online",
            "dirty_io_schedulers",
        ] {
            let expected = reference.call("erlang", "system_info", &[OwnedTerm::atom(selector)]);
            let input = Term::atom(global_atoms().intern(selector).unwrap());
            let actual =
                system_info_test_item(&crate::boot::test_node(), &mut Process::new(), input)
                    .unwrap()
                    .unwrap();
            assert_eq!(
                CallResult::Ok(to_owned(actual).unwrap()),
                expected,
                "{selector}"
            );
        }
    }

    #[test]
    fn alloc_a4_allocator_options_match_otp() {
        use OwnedTerm as O;

        fn reference_term(arguments: &[&str], eval: &str) -> O {
            let output = std::process::Command::new("erl")
                .args(arguments)
                .args([
                    "-noshell",
                    "-eval",
                    &format!(
                        "io:put_chars(standard_io,binary:encode_hex(term_to_binary({eval}))),halt()."
                    ),
                ])
                .output()
                .expect("reference erl process");
            assert!(
                output.status.success(),
                "reference erl failed: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            let encoded = std::str::from_utf8(&output.stdout).unwrap();
            let bytes = encoded
                .as_bytes()
                .as_chunks::<2>()
                .0
                .iter()
                .map(|pair| u8::from_str_radix(std::str::from_utf8(pair).unwrap(), 16).unwrap())
                .collect::<Vec<_>>();
            arinsal_etf::decode(&bytes).unwrap()
        }

        let default_output = reference_term(
            &[],
            "{[erlang:system_info({allocator,A}) || A <- [temp_alloc,sl_alloc,std_alloc,ll_alloc,eheap_alloc,ets_alloc,fix_alloc,literal_alloc,binary_alloc,driver_alloc]],erlang:system_info(allocator),erlang:system_info(alloc_util_allocators)}",
        );
        // All reference runs come before the node boots: the runtime ignores SIGCHLD as erts
        // does (sys.c erts_sys_unix_later_init), so a child spawned afterwards cannot be waited.
        let flagged_output = reference_term(
            &[
                "+S", "2:2", "+MHsbct", "100", "+MSas", "ageffcbf", "+MEacul", "75", "+MBatags",
                "true", "+MHt", "false", "+MHt", "true", "+MMmcs", "5",
            ],
            "{[erlang:system_info({allocator,A}) || A <- [eheap_alloc,sl_alloc,ets_alloc,binary_alloc]],erlang:system_info({allocator,mseg_alloc}),erlang:system_info(allocator)}",
        );
        let test_expected = reference_term(
            &["+MZe", "true"],
            "erlang:system_info({allocator,test_alloc})",
        );
        let O::Tuple(default_values) = &default_output else {
            panic!("OTP default allocator query was not a tuple");
        };
        let O::List {
            elems: default_infos,
            ..
        } = &default_values[0]
        else {
            panic!("OTP default allocator options were not a list");
        };
        arinsal_args::configure_allocator_options(arinsal_args::ActiveAllocatorOptions::default());

        fn project(value: &O) -> O {
            let O::List { elems, .. } = value else {
                return value.clone();
            };
            O::List {
                elems: elems
                    .iter()
                    .filter_map(|entry| {
                        let O::Tuple(fields) = entry else {
                            return None;
                        };
                        if fields.len() != 3 {
                            return None;
                        }
                        let O::List { elems, .. } = &fields[2] else {
                            return None;
                        };
                        let selected = elems
                            .iter()
                            .filter_map(|item| {
                                let O::Tuple(section) = item else {
                                    return None;
                                };
                                let Some(O::Atom(key)) = section.first() else {
                                    return None;
                                };
                                match key.as_str() {
                                    "options" | "versions" => None,
                                    "mbcs" | "sbcs" => {
                                        let O::List { elems, .. } = &section[1] else {
                                            return None;
                                        };
                                        let shape = elems
                                            .iter()
                                            .filter_map(|entry| {
                                                let O::Tuple(parts) = entry else {
                                                    return None;
                                                };
                                                let O::Atom(name) = parts.first()? else {
                                                    return None;
                                                };
                                                // Only multiblock carriers exist in every instance: which
                                                // instance holds a single-block carrier (a large heap)
                                                // depends on where boot work ran, and varies from one
                                                // erl run to the next.
                                                let carrier_present = key == "mbcs"
                                                    && name == "carriers"
                                                    && matches!(parts.get(1), Some(O::Int(count)) if *count > 0);
                                                Some(O::Tuple(vec![
                                                    O::Atom(name.clone()),
                                                    O::Atom(
                                                        if carrier_present { "present" } else { "section" }
                                                            .into(),
                                                    ),
                                                ]))
                                            })
                                            .collect();
                                        Some(O::Tuple(vec![
                                            O::Atom(key.clone()),
                                            O::List { elems: shape, tail: Box::new(O::Nil) },
                                        ]))
                                    }
                                    "calls" => {
                                        let O::List { elems, .. } = &section[1] else {
                                            return None;
                                        };
                                        let names = elems
                                            .iter()
                                            .filter_map(|entry| match entry {
                                                O::Tuple(parts) => parts.first().cloned(),
                                                _ => None,
                                            })
                                            .collect();
                                        Some(O::Tuple(vec![
                                            O::Atom(key.clone()),
                                            O::List { elems: names, tail: Box::new(O::Nil) },
                                        ]))
                                    }
                                    _ => None,
                                }
                            })
                            .collect();
                        Some(O::Tuple(vec![fields[1].clone(), O::List { elems: selected, tail: Box::new(O::Nil) }]))
                    })
                    .collect(),
                tail: Box::new(O::Nil),
            }
        }

        fn project_allocator_options(value: &O) -> O {
            let O::List { elems, .. } = value else {
                return value.clone();
            };
            O::List {
                elems: elems
                    .iter()
                    .filter_map(|entry| {
                        let O::Tuple(fields) = entry else {
                            return None;
                        };
                        if fields.len() != 3 {
                            return None;
                        }
                        let O::List { elems, .. } = &fields[2] else {
                            return None;
                        };
                        let sections = elems
                            .iter()
                            .filter(|item| {
                                matches!(item, O::Tuple(parts) if parts.first().is_some_and(|key| matches!(key, O::Atom(name) if name == "options" || name == "versions")))
                            })
                            .cloned()
                            .collect();
                        Some(O::Tuple(vec![
                            fields[1].clone(),
                            O::List { elems: sections, tail: Box::new(O::Nil) },
                        ]))
                    })
                    .collect(),
                tail: Box::new(O::Nil),
            }
        }

        for (index, name) in [
            "temp_alloc",
            "sl_alloc",
            "std_alloc",
            "ll_alloc",
            "eheap_alloc",
            "ets_alloc",
            "fix_alloc",
            "literal_alloc",
            "binary_alloc",
            "driver_alloc",
        ]
        .into_iter()
        .enumerate()
        {
            // The node first: erts initializes the persistent-term store with erl_init, before
            // any process exists.
            drop(crate::boot::test_node());
            let mut process = Process::new();
            let input = from_owned(
                &O::Tuple(vec![O::Atom("allocator".into()), O::Atom(name.into())]),
                &mut arinsal_bifs::ProcessHeapHandle(&mut process.heap),
            )
            .unwrap();
            let actual = system_info_test_item(&crate::boot::test_node(), &mut process, input)
                .unwrap()
                .unwrap();
            assert_eq!(
                project(&to_owned(actual).unwrap()),
                project(&default_infos[index]),
                "{name}"
            );
            assert_eq!(
                project_allocator_options(&to_owned(actual).unwrap()),
                project_allocator_options(&default_infos[index]),
                "{name} allocator options"
            );
        }

        for (selector, expected) in [
            (O::Atom("allocator".into()), &default_values[1]),
            (O::Atom("alloc_util_allocators".into()), &default_values[2]),
        ] {
            let mut process = Process::new();
            let input = from_owned(
                &selector,
                &mut arinsal_bifs::ProcessHeapHandle(&mut process.heap),
            )
            .unwrap();
            let actual = system_info_test_item(&crate::boot::test_node(), &mut process, input)
                .unwrap()
                .unwrap();
            assert_eq!(to_owned(actual).unwrap(), *expected, "{selector}");
        }

        let names = ["eheap_alloc", "sl_alloc", "ets_alloc", "binary_alloc"];
        let expected = flagged_output;
        let mut actual_infos = Vec::new();
        let active = arinsal_args::ActiveAllocatorOptions {
            schedulers: Some(2),
            flags: vec![
                arinsal_args::IgnoredFlag {
                    name: "+MHsbct".into(),
                    value: Some("100".into()),
                },
                arinsal_args::IgnoredFlag {
                    name: "+MHt".into(),
                    value: Some("false".into()),
                },
                arinsal_args::IgnoredFlag {
                    name: "+MHt".into(),
                    value: Some("true".into()),
                },
                arinsal_args::IgnoredFlag {
                    name: "+MSas".into(),
                    value: Some("ageffcbf".into()),
                },
                arinsal_args::IgnoredFlag {
                    name: "+MEacul".into(),
                    value: Some("75".into()),
                },
                arinsal_args::IgnoredFlag {
                    name: "+MBatags".into(),
                    value: Some("true".into()),
                },
                arinsal_args::IgnoredFlag {
                    name: "+MMmcs".into(),
                    value: Some("5".into()),
                },
            ],
            ..Default::default()
        };
        arinsal_args::configure_allocator_options(active);
        for name in names {
            let mut process = Process::new();
            let input = from_owned(
                &O::Tuple(vec![O::Atom("allocator".into()), O::Atom(name.into())]),
                &mut arinsal_bifs::ProcessHeapHandle(&mut process.heap),
            )
            .unwrap();
            actual_infos.push(
                to_owned(
                    system_info_test_item(&crate::boot::test_node(), &mut process, input)
                        .unwrap()
                        .unwrap(),
                )
                .unwrap(),
            );
        }
        let O::Tuple(flagged_expected) = &expected else {
            panic!("OTP flagged allocator result was not a tuple");
        };
        let O::List {
            elems: expected_infos,
            ..
        } = &flagged_expected[0]
        else {
            panic!("OTP flagged allocator options were not a list");
        };
        assert_eq!(actual_infos.len(), expected_infos.len());
        for (actual, expected) in actual_infos.iter().zip(expected_infos) {
            assert_eq!(
                project_allocator_options(actual),
                project_allocator_options(expected),
                "allocator options with +M switches"
            );
        }
        let mut process = Process::new();
        let input = Term::atom(global_atoms().intern("allocator").unwrap());
        let actual = system_info_test_item(&crate::boot::test_node(), &mut process, input)
            .unwrap()
            .unwrap();
        assert_eq!(
            to_owned(actual).unwrap(),
            flagged_expected[2],
            "global allocator configuration with +M switches"
        );
        let mut process = Process::new();
        let input = from_owned(
            &O::Tuple(vec![
                O::Atom("allocator".into()),
                O::Atom("mseg_alloc".into()),
            ]),
            &mut arinsal_bifs::ProcessHeapHandle(&mut process.heap),
        )
        .unwrap();
        let actual = system_info_test_item(&crate::boot::test_node(), &mut process, input)
            .unwrap()
            .unwrap();
        assert_eq!(
            project_allocator_options(&to_owned(actual).unwrap()),
            project_allocator_options(&flagged_expected[1]),
            "mseg allocator options with +MM switches"
        );

        arinsal_args::configure_allocator_options(arinsal_args::ActiveAllocatorOptions {
            flags: vec![arinsal_args::IgnoredFlag {
                name: "+MZe".into(),
                value: Some("true".into()),
            }],
            ..Default::default()
        });
        let mut process = Process::new();
        let input = from_owned(
            &O::Tuple(vec![
                O::Atom("allocator".into()),
                O::Atom("test_alloc".into()),
            ]),
            &mut arinsal_bifs::ProcessHeapHandle(&mut process.heap),
        )
        .unwrap();
        let actual = system_info_test_item(&crate::boot::test_node(), &mut process, input)
            .unwrap()
            .unwrap();
        assert_eq!(
            project_allocator_options(&to_owned(actual).unwrap()),
            project_allocator_options(&test_expected),
            "enabled test allocator options"
        );
        arinsal_args::configure_allocator_options(arinsal_args::ActiveAllocatorOptions::default());
    }

    #[test]
    fn sched_acct_queue_statistics_shapes_match_otp() {
        let Ok(reference) = RefErl::start() else {
            eprintln!("erl unavailable; skipping queue shape differential test");
            return;
        };
        for selector in [
            "run_queue_lengths",
            "run_queue_lengths_all",
            "active_tasks",
            "active_tasks_all",
        ] {
            let expected = reference.call("erlang", "statistics", &[OwnedTerm::atom(selector)]);
            let mut heap = VecHeap::new();
            let input = from_owned(&OwnedTerm::atom(selector), &mut heap).unwrap();
            let actual = statistics(&mut Process::new(), None, input)
                .and_then(|term| to_owned(term).map_err(|_| badarg()))
                .unwrap();
            match (&actual, &expected) {
                (
                    OwnedTerm::List { elems: actual, .. },
                    CallResult::Ok(OwnedTerm::List {
                        elems: expected, ..
                    }),
                ) => assert_eq!(actual.len(), expected.len(), "{selector}"),
                _ => panic!("queue statistics should be lists"),
            }
        }
    }

    #[test]
    fn sched_acct_run_queue_totals_equal_scheduler_slots() {
        let process = Process::new();
        let lengths = queue_counts(&process, None, false, false);
        let all = queue_counts(&process, None, false, true);
        assert_eq!(lengths.iter().sum::<u64>(), 0);
        assert_eq!(all.iter().sum::<u64>(), 0);
        assert!(all.len() > lengths.len());
    }

    #[test]
    fn statistics_shapes_and_badarg_match_otp() {
        let Ok(reference) = RefErl::start() else {
            eprintln!("erl unavailable; skipping statistics differential test");
            return;
        };
        for key in [
            "runtime",
            "wall_clock",
            "reductions",
            "exact_reductions",
            "run_queue",
            "run_queue_lengths",
            "total_run_queue_lengths",
            "context_switches",
            "garbage_collection",
            "io",
            "scheduler_wall_time",
            "total_active_tasks",
            "active_tasks",
        ] {
            let expected = reference.call("erlang", "statistics", &[OwnedTerm::atom(key)]);
            let mut input_heap = VecHeap::new();
            let input = from_owned(&OwnedTerm::atom(key), &mut input_heap).unwrap();
            let mut process = Process::new();
            let actual = statistics(&mut process, None, input)
                .and_then(|term| to_owned(term).map_err(|_| badarg()));
            match (actual, expected) {
                (Ok(OwnedTerm::Int(_)), CallResult::Ok(OwnedTerm::Int(_)))
                | (Ok(OwnedTerm::Tuple(_)), CallResult::Ok(OwnedTerm::Tuple(_)))
                | (Ok(OwnedTerm::List { .. }), CallResult::Ok(OwnedTerm::List { .. }))
                | (Ok(OwnedTerm::Atom(_)), CallResult::Ok(OwnedTerm::Atom(_))) => {}
                (actual, expected) => {
                    panic!("statistics({key}) shape mismatch: {actual:?} / {expected:?}")
                }
            }
        }
        let mut heap = VecHeap::new();
        let micro = from_owned(&OwnedTerm::atom("microstate_accounting"), &mut heap).unwrap();
        let actual = statistics(&mut Process::new(), None, micro)
            .and_then(|term| to_owned(term).map_err(|_| badarg()))
            .expect("microstate");
        assert_eq!(actual, OwnedTerm::atom("undefined"));
        let invalid = from_owned(&OwnedTerm::atom("invalid"), &mut heap).unwrap();
        assert!(statistics(&mut Process::new(), None, invalid).is_err());
    }
}
