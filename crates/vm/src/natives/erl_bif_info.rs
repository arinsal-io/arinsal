//! The process inspection and system information BIFs of erl_bif_info.c.
//!
//! Port of erts/emulator/beam/erl_bif_info.c (is_process_alive_1, is_process_alive_trap,
//! system_info_1, statistics_1, process_info_1, erts_internal_is_process_alive_2, get_module_info_1/2,
//! erts_internal_is_system_process_1, erts_internal_process_display_2,
//! erts_internal_system_check_1, erts_debug_lcnt_*, error_logger_warning_map_0,
//! erts_debug_get_internal_state_1, erts_debug_set_internal_state_2,
//! process_info_2), OTP-29.1.1.
//! Each BIF is `bif_table[].f` with `(c_p, reg, I)`.

use crate::Pid;
use crate::natives::bif::{
    bif_badarg, bif_trap_export, erts_bif_prep_error, erts_bif_prep_trap_ret,
};
use crate::utils::{non_neg, tuple};
use arinsal_beamasm::ProcessHeader;
use arinsal_term::exc::EXC_BADARG;
use arinsal_term::{ErtsCodePtr, Term, TermBuilder, atoms, erts_is_atom_utf8_bytes, global_atoms};

/// Build the global `ERTS_GLOBAL_LIT_OS_TYPE` and `ERTS_GLOBAL_LIT_OS_VERSION` terms.
// Port of erts/emulator/beam/erl_bif_info.c:6418-6445 (`os_info_init`), OTP-29.1.1.
pub(crate) fn os_info_init() {
    static INIT: std::sync::Once = std::sync::Once::new();
    INIT.call_once(|| {
        let intern = |name: &str| global_atoms().intern(name).expect("OS info atom");
        let os_type = Term::atom(intern("unix"));
        let flavor = Term::atom(intern(&os_flavor()));

        let mut build = arinsal_term::global_literal_allocate(3);
        let tuple = TermBuilder::new(&mut build).tuple2(os_type, flavor);
        arinsal_term::set_global_os_type(build.register(tuple));

        let mut build = arinsal_term::global_literal_allocate(4);
        let version = os_version();
        let elements = version.map(|value| Term::small(value).expect("OS version small int"));
        let tuple = TermBuilder::new(&mut build).tuple(&elements);
        arinsal_term::set_global_os_version(build.register(tuple));
    });
}

/// Lowercased `uname().sysname`, as `os_flavor` returns on Unix.
// Port of erts/emulator/sys/unix/sys.c:855-865 (`os_flavor`), OTP-29.1.1.
fn os_flavor() -> String {
    let uts = rustix::system::uname();
    uts.sysname().to_string_lossy().to_ascii_lowercase()
}

/// The first three dot-separated numeric fields of `uname().release`.
// Port of erts/emulator/sys/unix/sys.c:868-884 (`os_version`, `get_number`), OTP-29.1.1.
fn os_version() -> [i64; 3] {
    let uts = rustix::system::uname();
    let release = uts.release().to_string_lossy().into_owned();
    let mut rest = release.as_str();
    [
        os_version_number(&mut rest),
        os_version_number(&mut rest),
        os_version_number(&mut rest),
    ]
}

fn os_version_number(rest: &mut &str) -> i64 {
    if !rest.starts_with(|character: char| character.is_ascii_digit()) {
        return 0;
    }
    let end = rest.find('.').unwrap_or(rest.len());
    let component = &rest[..end];
    let digits = component
        .find(|character: char| !character.is_ascii_digit())
        .unwrap_or(component.len());
    *rest = if end == rest.len() {
        ""
    } else {
        &rest[end + 1..]
    };
    component[..digits].parse::<i32>().unwrap_or(0) as i64
}

/// `erlang:statistics/1` uses the calling scheduler's data for scheduler statistics.
// Port of erts/emulator/beam/erl_bif_info.c:4160 (statistics_1), OTP-29.1.1.
pub(crate) extern "C" fn statistics_1(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let [selector] = crate::bif_table::bif_args::<1>(reg);
    crate::native_hooks::from_raw(
        crate::erts_proc_sched_data(p, |p, esdp| statistics(p, esdp, selector))
            .expect("statistics runs on a scheduler")
            .word(),
    )
}

/// The `BIF_ARG_1 == am_*` chain of `statistics_1`, in the C order.
// Port of erts/emulator/beam/erl_bif_info.c:4160-4324 (statistics_1), OTP-29.1.1.
fn statistics(p: &mut crate::CP<'_>, esdp: &crate::ErtsSchedulerData, arg1: Term) -> Term {
    let am = Term::atom;
    if arg1 == am(atoms::SCHEDULER_WALL_TIME) || arg1 == am(atoms::SCHEDULER_WALL_TIME_ALL) {
        let all = arg1 == am(atoms::SCHEDULER_WALL_TIME_ALL);
        let res = crate::erts_sched_wall_time_request(p, esdp, false, false, true, all);
        if res.is_non_value() {
            return am(atoms::UNDEFINED);
        }
        erts_bif_prep_trap_ret(p, gather_sched_wall_time_res_trap(), &[res])
    } else if arg1 == am(atoms::TOTAL_ACTIVE_TASKS)
        || arg1 == am(atoms::TOTAL_RUN_QUEUE_LENGTHS)
        || arg1 == am(atoms::TOTAL_ACTIVE_TASKS_ALL)
        || arg1 == am(atoms::TOTAL_RUN_QUEUE_LENGTHS_ALL)
    {
        let active =
            arg1 == am(atoms::TOTAL_ACTIVE_TASKS) || arg1 == am(atoms::TOTAL_ACTIVE_TASKS_ALL);
        let all = arg1 == am(atoms::TOTAL_ACTIVE_TASKS_ALL)
            || arg1 == am(atoms::TOTAL_RUN_QUEUE_LENGTHS_ALL);
        non_neg(p, crate::erts_run_queues_len(active, all).iter().sum())
    } else if arg1 == am(atoms::ACTIVE_TASKS)
        || arg1 == am(atoms::RUN_QUEUE_LENGTHS)
        || arg1 == am(atoms::ACTIVE_TASKS_ALL)
        || arg1 == am(atoms::RUN_QUEUE_LENGTHS_ALL)
    {
        let incl_dirty_io =
            arg1 == am(atoms::ACTIVE_TASKS_ALL) || arg1 == am(atoms::RUN_QUEUE_LENGTHS_ALL);
        let active = arg1 == am(atoms::ACTIVE_TASKS) || arg1 == am(atoms::ACTIVE_TASKS_ALL);
        int_list(p, &crate::erts_run_queues_len(active, incl_dirty_io))
    } else if arg1 == am(atoms::MICROSTATE_ACCOUNTING) {
        // Port of erl_msacc.c:341 (erts_msacc_request, ERTS_MSACC_GATHER), OTP-29.1.1.
        let (reference, threads) = crate::erts_msacc_gather(p, esdp);
        erts_bif_prep_trap_ret(
            p,
            gather_msacc_res_trap(),
            &[
                reference,
                Term::make_small(i64::try_from(threads).unwrap_or(i64::MAX)),
            ],
        )
    } else if arg1 == am(atoms::CONTEXT_SWITCHES) {
        let total = crate::erts_get_total_context_switches();
        pair(p, total, 0)
    } else if arg1 == am(atoms::GARBAGE_COLLECTION) {
        let reference = crate::erl_gc::erts_gc_info_request(p, esdp);
        let export = GATHER_GC_INFO_RESULT_TRAP.get();
        erts_bif_prep_trap_ret(p, export, &[reference])
    } else if arg1 == am(atoms::REDUCTIONS) {
        let (total, delta) = crate::erts_get_total_reductions_with_diff();
        pair(p, total, delta)
    } else if arg1 == am(atoms::EXACT_REDUCTIONS) {
        let (total, delta) = crate::erts_get_exact_reductions_with_diff(esdp);
        pair(p, total, delta)
    } else if arg1 == am(atoms::RUNTIME) {
        let (total, delta) = super::erl_time_sup::erts_runtime_elapsed_both();
        clock_statistics_pair(p, total, delta)
    } else if arg1 == am(atoms::RUN_QUEUE) {
        non_neg(p, crate::erts_run_queues_len(false, false).iter().sum())
    } else if arg1 == am(atoms::WALL_CLOCK) {
        let (total, delta) = super::erl_time_sup::erts_wall_clock_elapsed_both(Some(esdp));
        clock_statistics_pair(p, total, delta)
    } else if arg1 == am(atoms::IO) {
        // Port of erl_bif_info.c:4297-4299 (statistics_1), OTP-29.1.1.
        let reference = crate::port::io::erts_request_io_bytes(p, esdp);
        let export = GATHER_IO_BYTES_TRAP.get();
        let schedulers = Term::small(esdp.scheduler_count() as i64)
            .expect("erts_no_schedulers is a small integer");
        erts_bif_prep_trap_ret(p, export, &[reference, schedulers])
    } else if erts_is_atom_utf8_bytes(b"run_queues", arg1) {
        int_tuple(p, &crate::erts_run_queues_len(false, true))
    } else {
        erts_bif_prep_error(p, EXC_BADARG)
    }
}

fn pair(p: &mut crate::CP<'_>, a: u64, b: u64) -> Term {
    let a = non_neg(p, a);
    let b = non_neg(p, b);
    tuple(p, &[a, b])
}

// Port of erts/emulator/beam/erl_bif_info.c (statistics_1, runtime and wall_clock), OTP-29.1.1.
fn clock_statistics_pair(p: &mut crate::CP<'_>, total: i64, delta: i64) -> Term {
    let mut heap = arinsal_term::ProcessHeapHandle(p.heap_mut());
    let mut terms = TermBuilder::new(&mut heap);
    let total = terms.int_from_i64(total);
    let delta = terms.int_from_i64(delta);
    tuple(p, &[total, delta])
}

fn int_list(p: &mut crate::CP<'_>, values: &[u64]) -> Term {
    let terms: Vec<Term> = values.iter().map(|value| non_neg(p, *value)).collect();
    crate::utils::cons_list(p, &terms)
}

fn int_tuple(p: &mut crate::CP<'_>, values: &[u64]) -> Term {
    let terms: Vec<Term> = values.iter().map(|value| non_neg(p, *value)).collect();
    tuple(p, &terms)
}

/// Validate the 6-tuple argument shared by `erts_internal:gather_alloc_histograms/1` and
/// `erts_internal:gather_carrier_info/1` and invoke the allocator gather entry point.
// Port of erts/emulator/beam/erl_bif_info.c:5678-5717 (`gather_histograms_helper`), OTP-29.1.1.
fn gather_histograms_helper(
    c_p: *mut ProcessHeader,
    arg_tuple: Term,
    gather: fn(
        &'static str,
        usize,
        usize,
        u64,
        i64,
        crate::natives::erl_alloc::alloc_info::ErtsIRefStorage,
    ) -> i64,
    allow_zero_width: bool,
) -> u64 {
    // ERTS_ALC_A_MIN (sys_alloc) ..= ERTS_ALC_A_MAX (test_alloc).
    const ALL_ALLOCATORS: [&str; 12] = [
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
        "test_alloc",
    ];
    let Some((
        6,
        [
            alloc_term,
            aux_term,
            width_term,
            start_term,
            flags_term,
            reference,
        ],
    )) = crate::natives::raw::tuple_prefix::<6>(arg_tuple)
    else {
        return bif_badarg(c_p);
    };
    let Some(&allocator) = alloc_term
        .as_atom()
        .and_then(|atom| global_atoms().text(atom))
        .and_then(|name| ALL_ALLOCATORS.iter().find(|&&candidate| candidate == name))
    else {
        return bif_badarg(c_p);
    };
    let (Some(aux_id), Some(width), Some(start), Some(flags)) = (
        arinsal_arith::big::to_i64(aux_term),
        arinsal_arith::big::to_i64(width_term),
        arinsal_arith::big::to_i64(start_term),
        arinsal_arith::big::to_i64(flags_term),
    ) else {
        return bif_badarg(c_p);
    };
    let no_aux = i64::from(arinsal_erts_process::ssi::erts_no_aux_work_threads());
    let min_width = if allow_zero_width { 0 } else { 1 };
    if aux_id < 0 || aux_id >= no_aux || !(min_width..=32).contains(&width) || start < 1 {
        return bif_badarg(c_p);
    }
    let Some(iref) = crate::natives::erl_alloc::alloc_info::ErtsIRefStorage::save(reference) else {
        return bif_badarg(c_p);
    };
    let msg_count = gather(
        allocator,
        aux_id as usize,
        width as usize,
        start as u64,
        flags,
        iref,
    );
    Term::make_small(msg_count).word()
}

/// `erts_internal:gather_alloc_histograms/1` invokes the allocator histogram gather callback.
// Port of erts/emulator/beam/erl_bif_info.c:5719-5723, OTP-29.1.1.
pub(crate) extern "C" fn erts_internal_gather_alloc_histograms_1(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let [request] = crate::bif_table::bif_args::<1>(reg);
    crate::native_hooks::from_raw(gather_histograms_helper(
        c_p,
        request,
        crate::natives::erts_debug::erts_alcu_gather_alloc_histograms,
        false,
    ))
}

/// `erts_internal:gather_carrier_info/1` invokes the carrier info gather callback.
// Port of erts/emulator/beam/erl_bif_info.c:5725-5728, OTP-29.1.1.
pub(crate) extern "C" fn erts_internal_gather_carrier_info_1(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let [request] = crate::bif_table::bif_args::<1>(reg);
    crate::native_hooks::from_raw(gather_histograms_helper(
        c_p,
        request,
        crate::natives::erts_debug::erts_alcu_gather_carrier_info,
        true,
    ))
}

/// `is_process_alive_trap`: `erts_export_put(am_erts_internal, am_is_process_alive, 1)`, the
/// Erlang function that sends the `is alive` request through the target's signal queue and
/// waits for the answer.
// Port of erts/emulator/beam/erl_bif_info.c (erts_bif_info_init: is_process_alive_trap),
// OTP-29.1.1.
static IS_PROCESS_ALIVE_TRAP: crate::export::ExportPtr = crate::export::ExportPtr::new();
static GATHER_SYSTEM_CHECK_RESULT_TRAP: crate::export::ExportPtr = crate::export::ExportPtr::new();
static GATHER_GC_INFO_RESULT_TRAP: crate::export::ExportPtr = crate::export::ExportPtr::new();
/// `gather_sched_wall_time_res_trap` (erl_bif_info.c).
static GATHER_SCHED_WALL_TIME_RES_TRAP: crate::export::ExportPtr = crate::export::ExportPtr::new();
/// `gather_msacc_res_trap` (erl_bif_info.c).
static GATHER_MSACC_RES_TRAP: crate::export::ExportPtr = crate::export::ExportPtr::new();

fn gather_sched_wall_time_res_trap() -> &'static arinsal_term::ExportEntry {
    GATHER_SCHED_WALL_TIME_RES_TRAP.get()
}

fn gather_msacc_res_trap() -> &'static arinsal_term::ExportEntry {
    GATHER_MSACC_RES_TRAP.get()
}
/// `gather_io_bytes_trap`: `erts_internal:gather_io_bytes/2`, which collects the replies of
/// `erts_request_io_bytes`.
// Port of erts/emulator/beam/erl_bif_info.c:78 (gather_io_bytes_trap), OTP-29.1.1.
static GATHER_IO_BYTES_TRAP: crate::export::ExportPtr = crate::export::ExportPtr::new();

/// `get_internal_state_blocked`: `erts_internal:get_internal_state_blocked/1`, which
/// `erts_debug:get_internal_state(node_and_dist_references)` traps to.
// Port of erts/emulator/beam/erl_bif_info.c:86 (get_internal_state_blocked), OTP-29.1.1.
static GET_INTERNAL_STATE_BLOCKED: crate::export::ExportPtr = crate::export::ExportPtr::new();

/// The exports `erts_bif_info_init` puts, in its order: the export table lists them in
/// creation order, so `get_module_info(Mod, exports)` shows the order of erts.
// Port of erts/emulator/beam/erl_bif_info.c:6447-6474 (erts_bif_info_init), OTP-29.1.1.
pub(crate) fn erts_bif_info_init() {
    // alloc_info_trap, alloc_sizes_trap.
    crate::natives::erl_alloc::alloc_info::init_trap_exports();
    crate::export::export_put_into(
        &GATHER_SCHED_WALL_TIME_RES_TRAP,
        "erts_internal",
        "gather_sched_wall_time_result",
        1,
    );
    crate::export::export_put_into(
        &GATHER_GC_INFO_RESULT_TRAP,
        "erlang",
        "gather_gc_info_result",
        1,
    );
    crate::export::export_put_into(&GATHER_IO_BYTES_TRAP, "erts_internal", "gather_io_bytes", 2);
    crate::export::export_put_into(
        &GATHER_MSACC_RES_TRAP,
        "erts_internal",
        "gather_microstate_accounting_result",
        2,
    );
    crate::export::export_put_into(
        &GATHER_SYSTEM_CHECK_RESULT_TRAP,
        "erts_internal",
        "gather_system_check_result",
        1,
    );
    crate::export::export_put_into(
        &IS_PROCESS_ALIVE_TRAP,
        "erts_internal",
        "is_process_alive",
        1,
    );
    crate::export::export_put_into(
        &GET_INTERNAL_STATE_BLOCKED,
        "erts_internal",
        "get_internal_state_blocked",
        1,
    );
}

/// `get_internal_state_blocked`, the target of `BIF_TRAP1` in `erts_debug_get_internal_state_1`.
pub(crate) fn get_internal_state_blocked_export() -> &'static arinsal_term::ExportEntry {
    GET_INTERNAL_STATE_BLOCKED.get()
}

fn is_process_alive_trap_export() -> &'static arinsal_term::ExportEntry {
    IS_PROCESS_ALIVE_TRAP.get()
}

/// `is_process_alive/1`.
// Port of erts/emulator/beam/erl_bif_info.c (is_process_alive_1), OTP-29.1.1.
pub(crate) extern "C" fn is_process_alive_1(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let [arg] = crate::bif_table::bif_args::<1>(reg);
    if Pid::from_term(arg).is_some() {
        if arg.tagged_word()
            == p.heap()
                .abi
                .common
                .id
                .load(std::sync::atomic::Ordering::Relaxed)
        {
            return crate::native_hooks::from_raw(crate::native_hooks::raw(Term::atom(
                atoms::TRUE,
            )));
        }
        // erts_proc_lookup_raw, then `rp->state`: an exiting process or one with signals in
        // its queue traps to `is_process_alive_trap`, which orders the answer after them.
        let found = crate::erts_proc_sched_data_ref(p.process(), |esdp| {
            esdp.is_quiet_word(arg.tagged_word())
        })
        .flatten();
        let result = match found {
            None => atoms::FALSE,
            Some(true) => atoms::TRUE,
            Some(false) => return crate::native_hooks::from_raw(alive_trap_return(p, arg)),
        };
        // ERTS_PROC_HAS_INCOMING_SIGNALS(BIF_P): signals from the inspected process to us must
        // be handled before the answer.
        // Port of erts/emulator/beam/erl_bif_info.c:4096-4102
        // (`ERTS_BIF_HANDLE_SIGNALS_FROM_RETURN`), OTP-29.1.1.
        let incoming = p
            .heap_mut()
            .abi
            .state
            .load(std::sync::atomic::Ordering::Acquire)
            & (crate::psflg::SIG_Q | crate::psflg::SIG_IN_Q)
            != 0;
        if incoming {
            return crate::native_hooks::from_raw(handle_alive_signals_return(
                p,
                arg,
                Term::atom(result),
            ));
        }
        return crate::native_hooks::from_raw(crate::native_hooks::raw(Term::atom(result)));
    }
    // is_external_pid of this node's old incarnation: `am_false`.
    if is_this_node_external_pid(arg) {
        return crate::native_hooks::from_raw(crate::native_hooks::raw(Term::atom(atoms::FALSE)));
    }
    crate::native_hooks::from_raw(bif_badarg(c_p))
}

/// `is_external_pid(term) && external_pid_dist_entry(term) == erts_this_dist_entry`:
/// a PID from an old incarnation of this node.
// Port of erts/emulator/beam/erl_bif_info.c:4106 (`is_process_alive_1`) and
// erl_bif_info.c:4941 (`erts_internal_is_system_process_1`), OTP-29.1.1.
#[cold]
#[inline(never)]
fn is_this_node_external_pid(term: Term) -> bool {
    !term.is_pid()
        && arinsal_term::raw::pid_node_name(term).is_some()
        && arinsal_term::raw::external_dist_entry_addr(term)
            == Some(arinsal_term::this_node_dist_entry_addr())
}

#[cold]
#[inline(never)]
// Port of erts/emulator/beam/erl_bif_info.c (is_process_alive_trap), OTP-29.1.1.
fn alive_trap_return(p: &mut crate::CP<'_>, pid: Term) -> u64 {
    bif_trap_export(p, is_process_alive_trap_export(), &[pid])
}

#[cold]
#[inline(never)]
// Port of erts/emulator/beam/erl_bif_info.c (ERTS_BIF_HANDLE_SIGNALS_FROM_RETURN), OTP-29.1.1.
fn handle_alive_signals_return(p: &mut crate::CP<'_>, pid: Term, result: Term) -> u64 {
    crate::natives::bif::handle_signals_from_return(p, pid, result).word()
}

/// `process_info/2`.
// Port of erts/emulator/beam/erl_bif_info.c (process_info_2 → process_info_bif), OTP-29.1.1.
pub(crate) extern "C" fn process_info_2(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let [pid, item] = crate::bif_table::bif_args::<2>(reg);
    crate::native_hooks::from_raw(
        crate::natives::proc::process_info_call(p, pid, Some(item)).word(),
    )
}

/// `fun_info/2`: `{What, Value}` for one item of a fun.
// Port of erts/emulator/beam/erl_bif_info.c (fun_info_2), OTP-29.1.1.
pub(crate) extern "C" fn fun_info_2(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let [fun, what] = crate::bif_table::bif_args::<2>(reg);
    if crate::natives::raw::is_not_any_fun(fun) {
        return crate::native_hooks::from_raw(crate::natives::bif::bif_badarg(c_p));
    }
    let funp = crate::natives::raw::fun_val(fun);
    let p = &mut crate::CP::bif_p(c_p);
    let local = crate::natives::raw::is_local_fun(funp);
    let (entry, mfa) = if local {
        let entry = crate::natives::raw::local_fun_entry(funp);
        let mfa = crate::erl_fun::erts_get_fun_mfa(entry, crate::code_ix::erts_active_code_ix());
        (Some(entry), mfa)
    } else {
        (
            None,
            Some(&crate::natives::raw::export_fun_entry(funp).info.mfa),
        )
    };
    const KEY_TYPE: Term = Term::atom(atoms::TYPE);
    const KEY_PID: Term = Term::atom(atoms::PID);
    const KEY_MODULE: Term = Term::atom(atoms::MODULE);
    const KEY_NEW_INDEX: Term = Term::atom(atoms::NEW_INDEX);
    const KEY_NEW_UNIQ: Term = Term::atom(atoms::NEW_UNIQ);
    const KEY_INDEX: Term = Term::atom(atoms::INDEX);
    const KEY_UNIQ: Term = Term::atom(atoms::UNIQ);
    const KEY_ENV: Term = Term::atom(atoms::ENV);
    const KEY_REFC: Term = Term::atom(atoms::REFC);
    const KEY_ARITY: Term = Term::atom(atoms::ARITY);
    const KEY_NAME: Term = Term::atom(atoms::NAME);
    let undefined = Term::atom(atoms::UNDEFINED);
    let value = match what {
        KEY_TYPE => Term::atom(if local { atoms::LOCAL } else { atoms::EXTERNAL }),
        KEY_PID if local => arinsal_term::ptab::erts_init_process_id(),
        KEY_PID => undefined,
        // An unloaded local fun still retains its module in its fun entry.
        KEY_MODULE => match mfa {
            Some(mfa) => crate::native_hooks::from_raw(mfa.module),
            None => Term::atom(entry.expect("unloaded local fun entry").module),
        },
        KEY_NEW_INDEX => entry.map_or(undefined, |entry| Term::make_small(i64::from(entry.index))),
        KEY_NEW_UNIQ => entry.map_or(undefined, |entry| {
            TermBuilder::new(&mut arinsal_term::ProcessHeapHandle(p.heap_mut()))
                .new_binary_from_data(&entry.uniq)
        }),
        KEY_INDEX => entry.map_or(undefined, |entry| {
            Term::make_small(i64::from(entry.old_index))
        }),
        KEY_UNIQ => entry.map_or(undefined, |entry| {
            Term::make_small(i64::from(entry.old_uniq))
        }),
        KEY_ENV => {
            let num_free = if local {
                crate::natives::raw::fun_num_free(funp)
            } else {
                0
            };
            let mut hp = p.heap_mut().alloc_halloc(3 + 2 * num_free);
            let mut list = Term::NIL;
            for index in (0..num_free).rev() {
                list =
                    arinsal_term::cons_at(hp, crate::natives::raw::fun_env_at(funp, index), list);
                hp = hp.wrapping_add(2);
            }
            return crate::native_hooks::from_raw(
                arinsal_term::tuple2_at(hp, what, list).tagged_word(),
            );
        }
        KEY_REFC => {
            if local {
                Term::make_small(1)
            } else {
                undefined
            }
        }
        KEY_ARITY => Term::make_small(i64::from(crate::natives::raw::fun_arity_from(funp))),
        KEY_NAME => match mfa {
            Some(mfa) => crate::native_hooks::from_raw(mfa.function),
            None => Term::NIL,
        },
        _ => return crate::native_hooks::from_raw(crate::natives::bif::bif_badarg(c_p)),
    };
    crate::native_hooks::from_raw(p.heap_mut().halloc_tuple2(what, value).tagged_word())
}

/// `fun_info_mfa/1`: `{Module, Function, Arity}` of a fun.
// Port of erts/emulator/beam/erl_bif_info.c (fun_info_mfa_1), OTP-29.1.1.
pub(crate) extern "C" fn fun_info_mfa_1(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let [fun] = crate::bif_table::bif_args::<1>(reg);
    if crate::natives::raw::is_not_any_fun(fun) {
        return crate::native_hooks::from_raw(crate::natives::bif::bif_badarg(c_p));
    }
    let funp = crate::natives::raw::fun_val(fun);
    let p = &mut crate::CP::bif_p(c_p);
    let hp = p.heap_mut().alloc_halloc(4);
    let (module, name) = if crate::natives::raw::is_local_fun(funp) {
        let entry = crate::natives::raw::local_fun_entry(funp);
        match crate::erl_fun::erts_get_fun_mfa(entry, crate::code_ix::erts_active_code_ix()) {
            // An unloaded fun reports its module and `[]` as its name.
            Some(mfa) => (
                crate::native_hooks::from_raw(mfa.module),
                crate::native_hooks::from_raw(mfa.function),
            ),
            None => (Term::atom(entry.module), Term::NIL),
        }
    } else {
        let mfa = &crate::natives::raw::export_fun_entry(funp).info.mfa;
        (
            crate::native_hooks::from_raw(mfa.module),
            crate::native_hooks::from_raw(mfa.function),
        )
    };
    let arity = Term::small(i64::from(crate::natives::raw::fun_arity_from(funp))).unwrap();
    crate::native_hooks::from_raw(crate::native_hooks::raw(arinsal_term::tuple3_at(
        hp, module, name, arity,
    )))
}

/// `process_info/1`: `process_info_bif` with `pi_1_keys_list`.
// Port of erts/emulator/beam/erl_bif_info.c:1560 (process_info_1), OTP-29.1.1.
pub(crate) extern "C" fn process_info_1(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let [pid] = crate::bif_table::bif_args::<1>(reg);
    crate::native_hooks::from_raw(crate::natives::proc::process_info_call(p, pid, None).word())
}

/// `erts_internal:is_process_alive/2`.
// Port of erts/emulator/beam/erl_bif_info.c:4049 (erts_internal_is_process_alive_2), OTP-29.1.1.
pub(crate) extern "C" fn erts_internal_is_process_alive_2(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let [pid, reference] = crate::bif_table::bif_args::<2>(reg);
    if Pid::from_term(pid).is_none() || reference.local_ref_numbers().is_none() {
        return crate::native_hooks::from_raw(crate::natives::bif::bif_badarg(c_p));
    }
    crate::native_hooks::from_raw(
        crate::erts_proc_sched_data(p, |p, esdp| {
            crate::signals::is_process_alive_2(p, esdp, pid, reference)
        })
        .expect("is_process_alive runs on a scheduler")
        .word(),
    )
}

/// `get_module_info/1`.
// Port of erts/emulator/beam/erl_bif_info.c:6010 (get_module_info_1), OTP-29.1.1.
pub(crate) extern "C" fn get_module_info_1(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let args = crate::bif_table::bif_args::<1>(reg);
    crate::native_hooks::from_raw(crate::natives::code::module_info(p, &args).word())
}

/// `get_module_info/2`.
// Port of erts/emulator/beam/erl_bif_info.c:6021 (get_module_info_2), OTP-29.1.1.
pub(crate) extern "C" fn get_module_info_2(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let args = crate::bif_table::bif_args::<2>(reg);
    crate::native_hooks::from_raw(crate::natives::code::module_info(p, &args).word())
}

/// `erts_internal:is_system_process/1`.
// Port of erts/emulator/beam/erl_bif_info.c:4932 (erts_internal_is_system_process_1), OTP-29.1.1.
pub(crate) extern "C" fn erts_internal_is_system_process_1(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let [target] = crate::bif_table::bif_args::<1>(reg);
    if let Some(pid) = Pid::from_term(target) {
        let is_system = crate::erl_process::erts_scheduler_if_started()
            .and_then(|scheduler| scheduler.static_flags(pid))
            .is_some_and(|flags| flags & crate::proc_create::ERTS_STC_FLG_SYSTEM_PROC != 0);
        return crate::native_hooks::from_raw(crate::native_hooks::raw(Term::atom(if is_system {
            atoms::TRUE
        } else {
            atoms::FALSE
        })));
    }
    if is_this_node_external_pid(target) {
        return crate::native_hooks::from_raw(crate::native_hooks::raw(Term::atom(atoms::FALSE)));
    }
    crate::native_hooks::from_raw(crate::natives::bif::bif_badarg(c_p))
}

/// `erts_internal:process_display/2`.
// Port of erts/emulator/beam/erl_bif_info.c:4133 (erts_internal_process_display_2), OTP-29.1.1.
pub(crate) extern "C" fn erts_internal_process_display_2(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let [target, display] = crate::bif_table::bif_args::<2>(reg);
    crate::native_hooks::from_raw(
        crate::natives::proc::process_display_call(c_p.cast(), target, display).word(),
    )
}

/// `erts_internal:system_check/1`.
// Port of erts/emulator/beam/erl_bif_info.c:4949 (erts_internal_system_check_1), OTP-29.1.1.
pub(crate) extern "C" fn erts_internal_system_check_1(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let [selector] = crate::bif_table::bif_args::<1>(reg);
    if selector != crate::atom_cache::put("schedulers") {
        return crate::native_hooks::from_raw(crate::natives::bif::bif_badarg(c_p));
    }
    crate::native_hooks::from_raw(erts_system_check_request(p).word())
}

/// `erts_system_check_request`: one reply from each scheduler, then trap to
/// `erts_internal:gather_system_check_result/1`.
// Port of erts/emulator/beam/erl_process.c:1459 (erts_system_check_request) and
// erl_bif_info.c:4952-4956 (`BIF_TRAP1(gather_system_check_res_trap, …)`), OTP-29.1.1.
fn erts_system_check_request(p: &mut crate::CP<'_>) -> Term {
    let reference = crate::natives::erl_bif_unique::erts_make_ref(p);
    crate::erts_proc_sched_data(p, |_, esdp| {
        system_check_raw::request_replies(esdp, reference);
    })
    .expect("system check runs on a scheduler");
    erts_bif_prep_trap_ret(p, GATHER_SYSTEM_CHECK_RESULT_TRAP.get(), &[reference])
}

#[cfg(test)]
mod info_tests;
#[path = "erl_bif_info/system_info.rs"]
mod system_info;
#[cfg(test)]
pub(crate) use system_info::system_info;
pub(crate) use system_info::{erts_print_system_version, system_info_1};

#[path = "erl_bif_info/system_check_raw.rs"]
mod system_check_raw;

/// `erts_debug:lcnt_clear/0` without `ERTS_ENABLE_LOCK_COUNT`.
// Port of erts/emulator/beam/erl_bif_info.c:6302 (erts_debug_lcnt_clear_0), OTP-29.1.1.
pub(crate) extern "C" fn erts_debug_lcnt_clear_0(
    _c_p: *mut ProcessHeader,
    _reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    crate::native_hooks::from_raw(crate::native_hooks::raw(Term::atom(atoms::ERROR)))
}

/// `erts_debug:lcnt_collect/0` without `ERTS_ENABLE_LOCK_COUNT`.
// Port of erts/emulator/beam/erl_bif_info.c:6313 (erts_debug_lcnt_collect_0), OTP-29.1.1.
pub(crate) extern "C" fn erts_debug_lcnt_collect_0(
    _c_p: *mut ProcessHeader,
    _reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    crate::native_hooks::from_raw(crate::native_hooks::raw(Term::atom(atoms::ERROR)))
}

/// `erts_debug:lcnt_control/1` without `ERTS_ENABLE_LOCK_COUNT`.
// Port of erts/emulator/beam/erl_bif_info.c:6348 (erts_debug_lcnt_control_1), OTP-29.1.1.
pub(crate) extern "C" fn erts_debug_lcnt_control_1(
    c_p: *mut ProcessHeader,
    _reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    crate::native_hooks::from_raw(crate::natives::bif::bif_badarg(c_p))
}

/// `erts_debug:lcnt_control/2` without `ERTS_ENABLE_LOCK_COUNT`.
// Port of erts/emulator/beam/erl_bif_info.c:6375 (erts_debug_lcnt_control_2), OTP-29.1.1.
pub(crate) extern "C" fn erts_debug_lcnt_control_2(
    c_p: *mut ProcessHeader,
    _reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    crate::native_hooks::from_raw(crate::natives::bif::bif_badarg(c_p))
}

/// `error_logger:warning_map/0`.
// Port of erts/emulator/beam/erl_bif_info.c:4327 (error_logger_warning_map_0), OTP-29.1.1.
pub(crate) extern "C" fn error_logger_warning_map_0(
    _c_p: *mut ProcessHeader,
    _reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    crate::native_hooks::from_raw(crate::native_hooks::raw(
        crate::utils::erts_error_logger_warnings(),
    ))
}

/// `erts_debug:get_internal_state/1`.
// Port of erts/emulator/beam/erl_bif_info.c:4339 (erts_debug_get_internal_state_1), OTP-29.1.1.
pub(crate) extern "C" fn erts_debug_get_internal_state_1(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let [selector] = crate::bif_table::bif_args::<1>(reg);
    crate::native_hooks::from_raw(
        crate::natives::erts_debug::internal_state_get(p, selector).word(),
    )
}

/// `erts_debug:set_internal_state/2`.
// Port of erts/emulator/beam/erl_bif_info.c:5036 (erts_debug_set_internal_state_2), OTP-29.1.1.
pub(crate) extern "C" fn erts_debug_set_internal_state_2(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let [selector, value] = crate::bif_table::bif_args::<2>(reg);
    crate::native_hooks::from_raw(
        crate::erts_proc_sched_data(p, |p, esdp| {
            crate::natives::erts_debug::internal_state_set(p, esdp, selector, value)
        })
        .expect("set_internal_state runs on a scheduler")
        .word(),
    )
}

#[cfg(test)]
mod os_version_tests {
    use super::os_version_number;
    use similar_asserts::assert_eq;

    #[test]
    fn os_version_number_uses_atoi_numeric_prefix() {
        let mut release = "12suffix.34.56";
        assert_eq!(os_version_number(&mut release), 12);
        assert_eq!(release, "34.56");
        assert_eq!(os_version_number(&mut release), 34);
        assert_eq!(os_version_number(&mut release), 56);
    }

    #[test]
    fn os_version_number_leaves_non_numeric_input_unconsumed() {
        let mut release = "suffix.34";
        assert_eq!(os_version_number(&mut release), 0);
        assert_eq!(release, "suffix.34");
    }

    #[test]
    fn is_this_node_external_pid_checks_dist_entry_and_type() {
        crate::boot::test_init_atoms();
        crate::node_tables::erts_init_node_tables();
        let mut heap = arinsal_term::VecHeap::new();
        let (this_atom, this_creation) = arinsal_term::this_node();
        let old_incarnation = arinsal_term::Node::new(this_atom, this_creation.wrapping_add(1));
        let old_pid = arinsal_term::TermBuilder::new(&mut heap).external_pid(old_incarnation, 1, 0);
        assert!(super::is_this_node_external_pid(old_pid));

        let other_atom = arinsal_term::global_atoms()
            .intern("other_node@localhost")
            .unwrap();
        let other_node = arinsal_term::Node::new(other_atom, 1);
        let other_pid = arinsal_term::TermBuilder::new(&mut heap).external_pid(other_node, 1, 0);
        assert!(!super::is_this_node_external_pid(other_pid));

        let old_port_node = arinsal_term::Node::new(this_atom, this_creation.wrapping_add(2));
        let old_port = arinsal_term::TermBuilder::new(&mut heap).external_port(old_port_node, 1);
        assert!(!super::is_this_node_external_pid(old_port));

        assert!(!super::is_this_node_external_pid(
            arinsal_term::Term::pid(1, 0).unwrap()
        ));
        assert!(!super::is_this_node_external_pid(arinsal_term::Term::atom(
            arinsal_term::atoms::FALSE
        )));
    }
}
