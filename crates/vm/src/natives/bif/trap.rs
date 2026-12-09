//! The hidden and public trap exports of bif.c and their continuation BIFs.
//!
//! Port of erts/emulator/beam/bif.c (erts_init_bif, bif_return_trap,
//! bif_handle_signals_return, erts_internal_await_exit_trap) and bif.h
//! (ERTS_BIF_HANDLE_SIGNALS_FROM_RETURN), OTP-29.1.1.

use arinsal_beamasm::ProcessHeader;
use arinsal_term::Term;
use std::sync::OnceLock;
use std::sync::atomic::Ordering;

static BIF_RETURN_TRAP_EXPORT: OnceLock<arinsal_term::ExportEntry> = OnceLock::new();
static BIF_HANDLE_SIGNALS_RETURN_EXPORT: OnceLock<arinsal_term::ExportEntry> = OnceLock::new();
static AWAIT_EXIT_TRAP_EXPORT: OnceLock<arinsal_term::ExportEntry> = OnceLock::new();
static DELAY_TRAP_EXPORT: OnceLock<&'static arinsal_term::ExportEntry> = OnceLock::new();
static SYSTEM_FLAG_SCHEDULER_WALL_TIME_EXPORT: OnceLock<&'static arinsal_term::ExportEntry> =
    OnceLock::new();
static AWAIT_SCHED_WALL_TIME_MODIFICATIONS_EXPORT: OnceLock<&'static arinsal_term::ExportEntry> =
    OnceLock::new();
static AWAIT_MICROSTATE_MODIFICATIONS_EXPORT: OnceLock<&'static arinsal_term::ExportEntry> =
    OnceLock::new();
static AWAIT_RESULT_EXPORT: OnceLock<&'static arinsal_term::ExportEntry> = OnceLock::new();
/// `set_cpu_topology_trap` (bif.c): `erlang:set_cpu_topology/1`.
static SET_CPU_TOPOLOGY_TRAP: OnceLock<&'static arinsal_term::ExportEntry> = OnceLock::new();
/// `erts_format_cpu_topology_trap` (bif.c): `erlang:format_cpu_topology/1`.
static ERTS_FORMAT_CPU_TOPOLOGY_TRAP: OnceLock<&'static arinsal_term::ExportEntry> =
    OnceLock::new();

/// `await_port_send_result_trap` (bif.c): `erts_internal:await_port_send_result/3`.
static AWAIT_PORT_SEND_RESULT_TRAP: OnceLock<&'static arinsal_term::ExportEntry> = OnceLock::new();

/// Initialize the hidden and public continuation exports owned by `bif.c`, in the order
/// `erts_init_bif` creates them (the export table lists exports in creation order).
// Port of erts/emulator/beam/bif.c:5527-5578 (erts_init_bif), OTP-29.1.1.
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
    crate::bif_traps::init_export_ref(&AWAIT_RESULT_EXPORT, "erts_internal", "await_result", 1);
    crate::bif_traps::init_bif_c_trap_exports();
    crate::bif_traps::init_hidden_export(
        &AWAIT_EXIT_TRAP_EXPORT,
        "erts_internal",
        "await_exit",
        0,
        crate::bif_table::bif!(await_exit_trap_0),
    );
    // flush_monitor_messages_trap, erts_convert_time_unit_trap.
    crate::signals::init_trap_exports();
    crate::natives::erl_time_sup::init_trap_exports();
    crate::bif_traps::init_export_ref(&SET_CPU_TOPOLOGY_TRAP, "erlang", "set_cpu_topology", 1);
    crate::bif_traps::init_export_ref(
        &ERTS_FORMAT_CPU_TOPOLOGY_TRAP,
        "erlang",
        "format_cpu_topology",
        1,
    );
    crate::bif_traps::init_export_ref(
        &AWAIT_PORT_SEND_RESULT_TRAP,
        "erts_internal",
        "await_port_send_result",
        3,
    );
    crate::bif_traps::init_export_ref(
        &SYSTEM_FLAG_SCHEDULER_WALL_TIME_EXPORT,
        "erts_internal",
        "system_flag_scheduler_wall_time",
        1,
    );
    crate::bif_traps::init_export_ref(
        &AWAIT_SCHED_WALL_TIME_MODIFICATIONS_EXPORT,
        "erts_internal",
        "await_sched_wall_time_modifications",
        2,
    );
    crate::bif_traps::init_export_ref(
        &AWAIT_MICROSTATE_MODIFICATIONS_EXPORT,
        "erts_internal",
        "await_microstate_accounting_modifications",
        3,
    );
}

/// `erts_delay_trap = erts_export_put(am_erlang, am_delay_trap, 2)`: the preloaded Erlang trap
/// target, not a native BIF export.
// Port of erts/emulator/beam/erl_init.c:319 (erl_init), OTP-29.1.1.
pub(crate) fn init_delay_trap() {
    crate::bif_traps::init_export_ref(&DELAY_TRAP_EXPORT, "erlang", "delay_trap", 2);
}

pub(crate) fn await_port_send_result_trap() -> &'static arinsal_term::ExportEntry {
    AWAIT_PORT_SEND_RESULT_TRAP
        .get()
        .copied()
        .expect("await_port_send_result_trap initialized by erl_init")
}

pub(crate) fn set_cpu_topology_trap() -> &'static arinsal_term::ExportEntry {
    SET_CPU_TOPOLOGY_TRAP
        .get()
        .copied()
        .expect("set_cpu_topology_trap initialized by erl_init")
}

pub(crate) fn erts_format_cpu_topology_trap() -> &'static arinsal_term::ExportEntry {
    ERTS_FORMAT_CPU_TOPOLOGY_TRAP
        .get()
        .copied()
        .expect("erts_format_cpu_topology_trap initialized by erl_init")
}

/// The `Export *erts_delay_trap` target installed by `erts_export_put`.
pub(crate) fn delay_trap_export() -> &'static arinsal_term::ExportEntry {
    DELAY_TRAP_EXPORT
        .get()
        .copied()
        .expect("delay_trap export initialized by erl_init")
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

/// The hidden `erts_internal:await_exit/0` trap export installed by `erts_init_bif`.
// Port of erts/emulator/beam/bif.c:5550-5551, OTP-29.1.1.
pub(crate) fn await_exit_trap_export() -> &'static arinsal_term::ExportEntry {
    AWAIT_EXIT_TRAP_EXPORT
        .get()
        .expect("await_exit_trap_export initialized by erl_init")
}

/// Handle incoming signals after `exit/2` sent a terminating signal to its own process.
// Port of erts/emulator/beam/bif.c:1699-1715 (`erts_internal_await_exit_trap`), OTP-29.1.1.
pub(crate) extern "C" fn await_exit_trap_0(
    c_p: *mut ProcessHeader,
    _reg: *mut u64,
    _i: u64,
) -> u64 {
    let p = &mut crate::CP::bif_p(c_p);
    let mut reds = p.heap().abi.fcalls;
    let max_reds = reds;
    let mut state = p.heap().abi.state.load(Ordering::Relaxed);
    crate::proc_create::raw::handle_incoming(p.as_ptr(), &mut state, &mut reds, max_reds, true);
    crate::natives::bif::bump_reds(p, reds.max(0));
    if state & crate::psflg::EXITING != 0 {
        return p.erts_bif_exited().word();
    }
    crate::bif_traps::vbump_all_reds(p);
    let regs = crate::beam_common::erts_proc_sched_x_reg_array(p.process());
    crate::natives::bif::erts_bif_prep_trap(p, regs, await_exit_trap_export(), &[]);
    arinsal_term::THE_NON_VALUE
}

pub(crate) fn system_flag_scheduler_wall_time_export() -> &'static arinsal_term::ExportEntry {
    SYSTEM_FLAG_SCHEDULER_WALL_TIME_EXPORT
        .get()
        .copied()
        .expect("system_flag_scheduler_wall_time initialized by erl_init")
}

pub(crate) fn await_sched_wall_time_modifications_export() -> &'static arinsal_term::ExportEntry {
    AWAIT_SCHED_WALL_TIME_MODIFICATIONS_EXPORT
        .get()
        .copied()
        .expect("await_sched_wall_time_modifications export initialized by erl_init")
}

pub(crate) fn await_microstate_modifications_export() -> &'static arinsal_term::ExportEntry {
    AWAIT_MICROSTATE_MODIFICATIONS_EXPORT
        .get()
        .copied()
        .expect("await_microstate_accounting_modifications initialized by erl_init")
}

/// `erlang:bif_return_trap/2`, the continuation of `ERTS_BIF_YIELD_RETURN`.
// Port of erts/emulator/beam/bif.c:5431-5450 (bif_return_trap), OTP-29.1.1.
pub(crate) extern "C" fn bif_return_trap_2(
    _c_p: *mut ProcessHeader,
    reg: *mut u64,
    _i: u64,
) -> u64 {
    let [value, tag] = crate::bif_table::bif_args::<2>(reg);
    bif_return_trap(value, tag).word()
}

fn bif_return_trap(value: Term, tag: Term) -> Term {
    if tag == Term::atom(arinsal_term::atoms::MULTI_SCHEDULING) {
        let msb = crate::erts_is_multi_scheduling_blocked();
        if msb > 0 {
            Term::atom(arinsal_term::atoms::BLOCKED)
        } else if msb < 0 {
            Term::atom(arinsal_term::atoms::BLOCKED_NORMAL)
        } else {
            // ERTS_INTERNAL_ERROR (global.h): `erts_exit(ERTS_ABORT_EXIT, ...)`.
            arinsal_term::erts_exit(
                arinsal_term::ExitMode::Abort,
                "bif.c:bif_return_trap(): Internal error: Unexpected multi scheduling block state\n",
            )
        }
    } else {
        value
    }
}

/// `erlang:bif_handle_signals_return/2`, the trap export of `ERTS_BIF_HANDLE_SIGNALS_FROM_RETURN`.
// Port of erts/emulator/beam/bif.c:5452-5498 (`bif_handle_signals_return`) and bif.h:527-528,
// OTP-29.1.1.
pub(crate) extern "C" fn bif_handle_signals_return_2(
    c_p: *mut ProcessHeader,
    reg: *mut u64,
    _i: u64,
) -> u64 {
    let [from, value] = crate::bif_table::bif_args::<2>(reg);
    crate::CP::bif_p(c_p)
        .bif_handle_signals_return(from, value)
        .word()
}

/// `ERTS_BIF_HANDLE_SIGNALS_FROM_RETURN`: `BIF_TRAP2` to `bif_handle_signals_return/2`.
// Port of erts/emulator/beam/bif.h:527-528, OTP-29.1.1.
#[cold]
#[inline(never)]
pub(crate) fn handle_signals_from_return(c_p: &mut crate::CP<'_>, from: Term, value: Term) -> Term {
    crate::natives::bif::erts_bif_prep_trap_ret(
        c_p,
        bif_handle_signals_return_export(),
        &[from, value],
    )
}
