//! Function pointer for every BIF export.
//!
//! Port of erts/emulator/beam/erl_bif_table.c (`bif_table[].f`), OTP-29.1.1.
//! The pointer is chosen once, when the export is created. The call fragment
//! branches to it with `(c_p, reg, I)`. `invoke_dispatch_bif` is not that pointer.

mod raw;
pub(crate) use raw::{bif_arg_vec, bif_args, bif_at, set_bif_arg};

use arinsal_beamasm::ProcessHeader;
use arinsal_term::ExportEntry;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicUsize, Ordering};

/// `BIF_RETTYPE (*)(BIF_ALIST)`: `(c_p, reg, I)`, the term or THE_NON_VALUE (0).
// Port of erts/emulator/beam/bif.h (BIF_ALIST, BIF_RETTYPE) and erl_bif_table.h (`ErtsBifFunc`),
// OTP-29.1.1.
pub(crate) type Bif = extern "C" fn(*mut ProcessHeader, *mut u64, u64) -> u64;

/// A BIF function's address, checked against [`Bif`] where it is taken.
macro_rules! bif {
    ($f:expr) => {{
        let f: $crate::bif_table::Bif = $f;
        f as usize
    }};
}
pub(crate) use bif;

/// Number of `bif_table` entries (erl_bif_table.h `BIF_SIZE`): one per bif.tab line.
pub(crate) const BIF_SIZE: usize = arinsal_spec::BIFS.len();

/// `bif_table[bif_number].f`, indexed by `Export.bif_number`. Zero for a BIF whose body is not
/// reached from native code yet (its export trampoline calls it).
// Port of erts/emulator/beam/erl_bif_table.c (`bif_table`), OTP-29.1.1. erts generates this
// array from bif.tab at build time; here each entry is written by `install_bifs` once, as the
// body each BIF reaches is still chosen per MFA (W2..Wn move bodies to their erts files).
static BIF_TABLE: [AtomicUsize; BIF_SIZE] = [const { AtomicUsize::new(0) }; BIF_SIZE];

/// `bif_trap_export[bif_number]`, initialized once with `erts_init_bif`'s table walk.
// Port of erts/emulator/beam/bif.c:5528-5530 (`BIF_TRAP_EXPORT` entries), OTP-29.1.1.
static BIF_TRAP_EXPORTS: [OnceLock<ExportEntry>; BIF_SIZE] = [const { OnceLock::new() }; BIF_SIZE];

pub(crate) const BIF_ERLANG_ADLER32_2: usize = 2;
pub(crate) const BIF_ERLANG_APPEND_2: usize = 238;
pub(crate) const BIF_ERLANG_MINUSMINUS_2: usize = 239;
pub(crate) const BIF_ERLANG_PLUSPLUS_2: usize = 237;
pub(crate) const BIF_ERLANG_SUBTRACT_2: usize = 240;
pub(crate) const BIF_ERLANG_BINARY_TO_LIST_1: usize = 5;
pub(crate) const BIF_ERLANG_BINARY_TO_LIST_3: usize = 6;
pub(crate) const BIF_ERLANG_BITSTRING_TO_LIST_1: usize = 355;
pub(crate) const BIF_ERLANG_CRC32_2: usize = 9;
pub(crate) const BIF_ERLANG_DELETE_MODULE_1: usize = 12;
pub(crate) const BIF_ERLANG_DIST_CTRL_GET_DATA_1: usize = 115;
pub(crate) const BIF_ERLANG_FINISH_AFTER_ON_LOAD_2: usize = 369;
pub(crate) const BIF_ERLANG_FINISH_LOADING_1: usize = 410;
pub(crate) const BIF_ERLANG_HALT_2: usize = 34;
pub(crate) const BIF_ERLANG_IOLIST_TO_BINARY_1: usize = 348;
pub(crate) const BIF_BINARY_LIST_TO_BIN_1: usize = 385;
pub(crate) const BIF_ERLANG_LIST_TO_BINARY_1: usize = 43;
pub(crate) const BIF_ERLANG_LIST_TO_BITSTRING_1: usize = 354;
pub(crate) const BIF_ERLANG_MD5_UPDATE_2: usize = 57;
pub(crate) const BIF_ERLANG_PHASH2_1: usize = 36;
pub(crate) const BIF_ERLANG_PHASH2_2: usize = 37;
pub(crate) const BIF_ERLANG_PROCESS_INFO_1: usize = 82;
pub(crate) const BIF_ERLANG_PROCESS_INFO_2: usize = 83;
pub(crate) const BIF_ERLANG_SEND_2: usize = 235;
pub(crate) const BIF_ERLANG_SEND_3: usize = 236;
pub(crate) const BIF_ERLANG_SYSTEM_FLAG_2: usize = 192;
pub(crate) const BIF_ERLANG_TRACE_INFO_2: usize = 150;
pub(crate) const BIF_ERTS_DEBUG_SET_INTERNAL_STATE_2: usize = 329;
pub(crate) const BIF_ERTS_INTERNAL_ERASE_PERSISTENT_TERMS_0: usize = 468;
pub(crate) const BIF_ERTS_INTERNAL_PORT_COMMAND_3: usize = 122;
pub(crate) const BIF_ERTS_INTERNAL_PURGE_MODULE_2: usize = 439;
pub(crate) const BIF_ERTS_INTERNAL_TRACE_3: usize = 149;
pub(crate) const BIF_ERTS_INTERNAL_TRACE_4: usize = 514;
pub(crate) const BIF_ERTS_INTERNAL_TRACE_INFO_3: usize = 516;
pub(crate) const BIF_ERTS_INTERNAL_TRACE_PATTERN_3: usize = 148;
pub(crate) const BIF_ERTS_INTERNAL_TRACE_PATTERN_4: usize = 515;
pub(crate) const BIF_ERTS_INTERNAL_TRACE_SESSION_DESTROY_1: usize = 513;
pub(crate) const BIF_ERTS_LITERAL_AREA_COLLECTOR_RELEASE_AREA_SWITCH_0: usize = 144;
pub(crate) const BIF_ETS_INFO_1: usize = 267;
pub(crate) const BIF_ETS_INFO_2: usize = 268;
pub(crate) const BIF_ETS_INSERT_2: usize = 282;
pub(crate) const BIF_ETS_INSERT_NEW_2: usize = 283;
pub(crate) const BIF_ETS_INTERNAL_DELETE_ALL_2: usize = 461;
pub(crate) const BIF_ETS_LOOKUP_2: usize = 264;
pub(crate) const BIF_ETS_MEMBER_2: usize = 277;
pub(crate) const BIF_ETS_SELECT_1: usize = 288;
pub(crate) const BIF_LISTS_KEYFIND_3: usize = 323;
pub(crate) const BIF_LISTS_KEYMEMBER_3: usize = 321;
pub(crate) const BIF_LISTS_KEYSEARCH_3: usize = 322;
pub(crate) const BIF_LISTS_MEMBER_2: usize = 319;
pub(crate) const BIF_LISTS_REVERSE_2: usize = 320;
pub(crate) const BIF_MAPS_FROM_KEYS_2: usize = 499;
pub(crate) const BIF_MAPS_FROM_LIST_1: usize = 423;
pub(crate) const BIF_MAPS_KEYS_1: usize = 425;
pub(crate) const BIF_MAPS_VALUES_1: usize = 430;
pub(crate) const BIF_PERSISTENT_TERM_ERASE_1: usize = 466;
pub(crate) const BIF_PERSISTENT_TERM_GET_0: usize = 465;
pub(crate) const BIF_PERSISTENT_TERM_PUT_2: usize = 463;
pub(crate) const BIF_PERSISTENT_TERM_PUT_NEW_2: usize = 541;

/// Build the `BIF_TRAP_EXPORT` entry paired with every generated BIF index.
// Port of erts/emulator/beam/bif.c:5528-5530 (`erts_init_bif` table walk), OTP-29.1.1.
pub(crate) fn init_trap_exports() {
    for bif in arinsal_spec::BIFS {
        let index = usize::from(bif.index);
        let function = function(i32::from(bif.index));
        crate::bif_traps::init_hidden_export(
            &BIF_TRAP_EXPORTS[index],
            bif.module,
            bif.name,
            u32::from(bif.arity),
            function,
        );
    }
}

/// `BIF_TRAP_EXPORT(bif_number)`.
// Port of erts/emulator/beam/bif.h (`BIF_TRAP_EXPORT`), OTP-29.1.1.
pub(crate) fn trap_export(bif_number: usize) -> &'static ExportEntry {
    BIF_TRAP_EXPORTS[bif_number]
        .get()
        .expect("BIF trap exports initialized by erl_init")
}

/// BIF index generated from the OTP `bif.tab` order for a literal native declaration.
pub(crate) const fn bif_index(module: &str, name: &str, arity: u8) -> usize {
    let mut index = 0;
    while index < arinsal_spec::BIFS.len() {
        let bif = &arinsal_spec::BIFS[index];
        if const_str_eq(bif.module, module) && const_str_eq(bif.name, name) && bif.arity == arity {
            return bif.index as usize;
        }
        index += 1;
    }
    panic!("BIF is absent from OTP bif.tab")
}

const fn const_str_eq(left: &str, right: &str) -> bool {
    let left = left.as_bytes();
    let right = right.as_bytes();
    if left.len() != right.len() {
        return false;
    }
    let mut index = 0;
    while index < left.len() {
        if left[index] != right[index] {
            return false;
        }
        index += 1;
    }
    true
}

/// `bif_table[bif_number].f`, or 0.
pub(crate) fn function(bif_number: i32) -> usize {
    usize::try_from(bif_number)
        .ok()
        .and_then(|number| BIF_TABLE.get(number))
        .map_or(0, |f| f.load(Ordering::Acquire))
}

/// Whether the export's BIF-table index names a light BIF (`ubif` or `bif`).
// Port of erts/emulator/beam/jit/arm/instr_bif.cpp (light-BIF call selection), OTP-29.1.1.
#[cfg(target_arch = "aarch64")]
pub(crate) fn is_light_bif(bif_number: i32) -> bool {
    usize::try_from(bif_number)
        .ok()
        .and_then(|index| arinsal_spec::BIFS.get(index))
        .is_some_and(|bif| bif.kind != arinsal_spec::BifKind::Hbif)
}

/// Sets `bif_table[bif_number].f` (install_bifs).
// Port of erts/emulator/beam/jit/beam_jit_main.cpp (install_bifs), OTP-29.1.1.
pub(crate) fn install(bif_number: i32, f: usize) {
    if let Some(entry) = usize::try_from(bif_number)
        .ok()
        .and_then(|number| BIF_TABLE.get(number))
    {
        entry.store(f, Ordering::Release);
    }
}

/// Whether `bif_table[]` has a body of its own for this BIF, as `install_bifs` would set it.
// Port of erts/emulator/beam/erl_bif_table.c (`bif_table[].f`), OTP-29.1.1.
pub fn has_function(module: &str, function: &str, arity: u8) -> bool {
    special(module, function, arity).is_some()
}

/// The `Export*` of the BIF being called (0 when `c_p->current` is null): the call fragment
/// points `c_p->current` at the export's `info.mfa` before it calls `bif_table[].f`.
// Port of erts/emulator/beam/jit/arm/instr_bif.cpp:399-405 (call_light_bif_shared stores
// `&exp->info.mfa` in `c_p->current`) and export.h (`ErtsContainerOf(mfa, Export, info.mfa)`),
// OTP-29.1.1.
pub(crate) fn current_export(header: *mut ProcessHeader) -> u64 {
    match raw::header_current(header) {
        0 => 0,
        mfa => mfa - u64::from(arinsal_term::EXPORT_MFA_OFFSET),
    }
}

/// Runs the BIF export selected for an MFA in the executor: the same function the call
/// fragments branch to, with `(c_p, reg, I)`. `None` when erts did not install a body.
// Port of erts/emulator/beam/beam_common.c:1520-1561 (apply/fixed_apply obtain the export with
// erts_export_get_or_make_stub) and beam_bp.c (erts_bif_trace dispatches `(*bif)(p, args, I)`),
// OTP-29.1.1.
#[cfg_attr(
    target_arch = "x86_64",
    allow(
        dead_code,
        reason = "legacy executor apply layer: on x86 only the dirty BIF continuation reached it"
    )
)]
pub(crate) fn call_from_executor(
    process: &mut crate::Process,
    reg: &mut [arinsal_term::Term],
    module: &str,
    function: &str,
    arity: usize,
) -> Option<Result<arinsal_term::Term, crate::VmError>> {
    let arity8 = u8::try_from(arity).ok()?;
    let atoms = arinsal_term::global_atoms();
    let (module_atom, function_atom) = (atoms.get(module)?, atoms.get(function)?);
    let mfa = (module_atom, function_atom, u32::from(arity8));
    let active_export = crate::export::active_export_entry(mfa);
    // A visible BIF export selects its body by `Export.bif_number`; hidden trap exports keep
    // their `BIF_TRAP_EXPORT` function in the trampoline.
    let (func, mfa) = if let Some(export) = active_export.filter(|export| export.bif_number() >= 0)
    {
        let function = function_at(usize::try_from(export.bif_number()).ok()?)?;
        (function, export.mfa())
    } else if arinsal_spec::bif_lookup(module, function, arity8).is_some() {
        let export = crate::export::export_entry_or_stub(mfa);
        let function = function_at(usize::try_from(export.bif_number()).ok()?)?;
        (function, export.mfa())
    } else {
        let bif = raw::bif_at(trap_function(module, function, arity8)?);
        let export =
            crate::beamasm_integration::bif_mfa_export(module, function, u32::from(arity8))?;
        (bif, export.mfa())
    };
    // The executor calls the BIF as its export entry does: the trampoline stores
    // `&exp->info.mfa` in `c_p->current` first, which BIF_ERROR and BIF_TRAP* name.
    process.heap.abi.current = std::ptr::from_ref(mfa).cast();
    let reg_ptr = reg.as_mut_ptr().cast::<u64>();
    // The call fragment keeps `I` in TMP_MEM1q for the BIF (call_light_bif_shared); the executor
    // stores its call site there, or the BIF would read the previous call's `I`.
    if let Some(registers) =
        crate::native_hooks::registers_at(arinsal_beamasm::SchedulerRegisters::from_reg(reg_ptr))
    {
        registers.extra_tmp[1] = process.native_call_pc as u64;
    }
    let c_p = std::ptr::from_mut(process).cast::<ProcessHeader>();
    let raw = crate::beam_jit_common::beam_jit_call_bif(c_p, reg_ptr, 0, func, arity);
    if raw != arinsal_term::THE_NON_VALUE {
        return Some(Ok(crate::native_hooks::from_raw(raw)));
    }
    // Port of erts/emulator/beam/beam_common.c (handle_error, save_stacktrace): the failure
    // names `c_p->current` (the called export, or the BIF that first trapped after
    // `ERTS_BIF_PREP_ERROR_TRAPPED*`) with the arguments in the X registers.
    let named = crate::raw::beam_common_ffi::code_mfa(process.heap.abi.current as usize as u64)
        .and_then(|(module, function, arity)| {
            let atoms = arinsal_term::global_atoms();
            Some((atoms.text(module)?, atoms.text(function)?, arity as usize))
        });
    let (module, function, arity) = named.unwrap_or((module, function, arity));
    let freason = process.heap.abi.exc.freason;
    let error = if freason != 0 && freason != arinsal_term::exc::TRAP {
        crate::VmError::Freason(freason)
    } else {
        // BIF_TRAP*: the executor makes the trap export's call next. ERTS_BIF_YIELD is
        // completed by the scheduler after the native call has returned.
        match crate::bif_traps::take_export_trap(process, reg) {
            Some(trap) => crate::VmError::TrapExport(trap),
            None => match process
                .cold
                .as_mut()
                .and_then(|cold| cold.bif_outcome.take())
            {
                Some(outcome) => *outcome,
                None => crate::VmError::Unsupported(format!(
                    "{module}:{function}/{arity}: BIF_TRAP from the executor"
                )),
            },
        }
    };
    Some(Err(error))
}

/// Whether erts installed a BIF body at `f`.
#[cfg_attr(
    target_arch = "x86_64",
    allow(
        dead_code,
        reason = "legacy executor apply layer: on x86 only the dirty BIF continuation reached it"
    )
)]
pub(crate) fn is_body(f: usize) -> bool {
    f != 0
}

/// The [`Bif`] at `bif_table[index]`.
#[cfg_attr(
    target_arch = "x86_64",
    allow(
        dead_code,
        reason = "legacy executor apply layer: on x86 only the dirty BIF continuation reached it"
    )
)]
fn function_at(index: usize) -> Option<Bif> {
    let address = BIF_TABLE.get(index)?.load(Ordering::Acquire);
    if !is_body(address) {
        return None;
    }
    Some(raw::bif_at(address))
}

use crate::natives::{
    beam_debug, bif_phash2, binary, erl_arith, erl_bif_atomics, erl_bif_binary, erl_bif_chksum,
    erl_bif_coverage, erl_bif_ddll, erl_bif_guard, erl_bif_info, erl_bif_lists, erl_bif_op,
    erl_bif_re, erl_bif_unique, erl_db, erl_hl_timer, erl_iolist, erl_map, erl_math,
    erl_proc_sig_queue, erl_process_dict, erl_ptab, erl_record, erl_time_sup, erl_unicode,
    external, register,
};

/// `bif_table[i].f` for a BIF declared in `bif.tab`.
///
/// The lookup runs when the export is interned, not on the call. Each BIF entry points at its
/// erts body.
pub(crate) fn special(module: &str, function: &str, arity: u8) -> Option<usize> {
    let func = match (module, function, arity) {
        // beam_debug.c
        ("erts_debug", "breakpoint", 2) => {
            bif!(crate::natives::erl_debugger::erts_debug_breakpoint_2)
        }
        // erl_debugger.c
        ("erl_debugger", "supported", 0) => {
            bif!(crate::natives::erl_debugger::erl_debugger_supported_0)
        }
        ("erl_debugger", "instrumentations", 0) => {
            bif!(crate::natives::erl_debugger::erl_debugger_instrumentations_0)
        }
        ("erl_debugger", "toggle_instrumentations", 1) => {
            bif!(crate::natives::erl_debugger::erl_debugger_toggle_instrumentations_1)
        }
        ("erl_debugger", "register", 1) => {
            bif!(crate::natives::erl_debugger::erl_debugger_register_1)
        }
        ("erl_debugger", "unregister", 2) => {
            bif!(crate::natives::erl_debugger::erl_debugger_unregister_2)
        }
        ("erl_debugger", "whereis", 0) => {
            bif!(crate::natives::erl_debugger::erl_debugger_whereis_0)
        }
        ("erl_debugger", "breakpoint", 3) => {
            bif!(crate::natives::erl_debugger::erl_debugger_breakpoint_3)
        }
        ("erl_debugger", "breakpoints", 1) => {
            bif!(crate::natives::erl_debugger::erl_debugger_breakpoints_1)
        }
        ("erl_debugger", "breakpoints", 3) => {
            bif!(crate::natives::erl_debugger::erl_debugger_breakpoints_3)
        }
        ("erl_debugger", "stack_frames", 2) => {
            bif!(crate::natives::erl_debugger::erl_debugger_stack_frames_2)
        }
        ("erl_debugger", "peek_stack_frame_slot", 4) => {
            bif!(crate::natives::erl_debugger::erl_debugger_peek_stack_frame_slot_4)
        }
        ("erl_debugger", "xregs_count", 1) => {
            bif!(crate::natives::erl_debugger::erl_debugger_xregs_count_1)
        }
        ("erl_debugger", "peek_xreg", 3) => {
            bif!(crate::natives::erl_debugger::erl_debugger_peek_xreg_3)
        }
        ("erts_internal", "notify_breakpoint_hit", 3) => {
            bif!(crate::natives::erl_debugger::erts_internal_notify_breakpoint_hit_3)
        }
        // erl_bif_re.c
        ("re", "run", 2) => bif!(erl_bif_re::re_run_2),
        ("re", "run", 3) => bif!(erl_bif_re::re_run_3),
        ("re", "internal_run", 4) => bif!(erl_bif_re::re_internal_run_4),
        ("re", "version", 0) => bif!(erl_bif_re::re_version_0),
        ("re", "compile", 1) => bif!(erl_bif_re::re_compile_1),
        ("re", "compile", 2) => bif!(erl_bif_re::re_compile_2),
        ("re", "inspect", 2) => bif!(erl_bif_re::re_inspect_2),
        ("re", "import", 1) => bif!(erl_bif_re::re_import_1),
        // erl_record.c
        ("records", "create", 4) => bif!(erl_record::records_create_4),
        ("records", "update", 4) => bif!(erl_record::records_update_4),
        ("records", "get", 2) => bif!(erl_record::records_get_2),
        ("records", "get_module", 1) => bif!(erl_record::records_get_module_1),
        ("records", "get_name", 1) => bif!(erl_record::records_get_name_1),
        ("records", "get_field_names", 1) => bif!(erl_record::records_get_field_names_1),
        ("records", "is_exported", 1) => bif!(erl_record::records_is_exported_1),
        ("records", "get_definition", 2) => bif!(erl_record::records_get_definition_2),
        // erl_bif_coverage.c
        ("code", "coverage_support", 0) => bif!(erl_bif_coverage::code_coverage_support_0),
        ("code", "set_coverage_mode", 1) => bif!(erl_bif_coverage::code_set_coverage_mode_1),
        ("code", "get_coverage_mode", 0) => bif!(erl_bif_coverage::code_get_coverage_mode_0),
        ("code", "get_coverage_mode", 1) => bif!(erl_bif_coverage::code_get_coverage_mode_1),
        ("code", "get_coverage", 2) => bif!(erl_bif_coverage::code_get_coverage_2),
        ("code", "reset_coverage", 1) => bif!(erl_bif_coverage::code_reset_coverage_1),
        // erl_ptab.c / bif.c
        ("erlang", "processes", 0) => bif!(erl_ptab::processes_0),
        ("erlang", "ports", 0) => bif!(erl_ptab::ports_0),
        // register.c
        ("erlang", "register", 2) => bif!(register::register_2),
        ("erlang", "unregister", 1) => bif!(register::unregister_1),
        ("erlang", "whereis", 1) => bif!(register::whereis_1),
        ("erlang", "registered", 0) => bif!(register::registered_0),
        // erl_bif_info.c
        ("erlang", "statistics", 1) => bif!(erl_bif_info::statistics_1),
        ("erts_internal", "gather_alloc_histograms", 1) => {
            bif!(erl_bif_info::erts_internal_gather_alloc_histograms_1)
        }
        ("erts_internal", "gather_carrier_info", 1) => {
            bif!(erl_bif_info::erts_internal_gather_carrier_info_1)
        }
        ("erlang", "is_process_alive", 1) => bif!(erl_bif_info::is_process_alive_1),
        ("erlang", "system_info", 1) => bif!(erl_bif_info::system_info_1),
        ("erlang", "fun_info", 2) => bif!(erl_bif_info::fun_info_2),
        ("erlang", "fun_info_mfa", 1) => bif!(erl_bif_info::fun_info_mfa_1),
        ("erlang", "process_info", 1) => bif!(erl_bif_info::process_info_1),
        ("erlang", "get_module_info", 1) => bif!(erl_bif_info::get_module_info_1),
        ("erlang", "get_module_info", 2) => bif!(erl_bif_info::get_module_info_2),
        ("erts_internal", "is_process_alive", 2) => {
            bif!(erl_bif_info::erts_internal_is_process_alive_2)
        }
        ("erts_internal", "is_system_process", 1) => {
            bif!(erl_bif_info::erts_internal_is_system_process_1)
        }
        ("erts_internal", "process_display", 2) => {
            bif!(erl_bif_info::erts_internal_process_display_2)
        }
        ("erts_internal", "system_check", 1) => bif!(erl_bif_info::erts_internal_system_check_1),
        ("erts_debug", "lcnt_clear", 0) => {
            bif!(crate::natives::erl_dirty_bif_wrap::schedule_dirty_cpu_erts_debug_lcnt_clear_0)
        }
        ("erts_debug", "lcnt_collect", 0) => {
            bif!(crate::natives::erl_dirty_bif_wrap::schedule_dirty_cpu_erts_debug_lcnt_collect_0)
        }
        ("erts_debug", "lcnt_control", 1) => bif!(erl_bif_info::erts_debug_lcnt_control_1),
        ("erts_debug", "lcnt_control", 2) => {
            bif!(crate::natives::erl_dirty_bif_wrap::schedule_dirty_cpu_erts_debug_lcnt_control_2)
        }
        ("error_logger", "warning_map", 0) => bif!(erl_bif_info::error_logger_warning_map_0),
        ("erts_debug", "get_internal_state", 1) => {
            bif!(erl_bif_info::erts_debug_get_internal_state_1)
        }
        ("erts_debug", "set_internal_state", 2) => {
            bif!(erl_bif_info::erts_debug_set_internal_state_2)
        }
        // bif.c
        ("erlang", "make_fun", 3) => bif!(crate::natives::bif::make_fun_3),
        ("erlang", "bump_reductions", 1) => bif!(crate::natives::bif::bump_reductions_1),
        ("erlang", "process_info", 2) => bif!(erl_bif_info::process_info_2),
        // external.c
        ("erlang", "term_to_binary", 1) => bif!(external::term_to_binary_1),
        ("erlang", "term_to_binary", 2) => bif!(external::term_to_binary_2),
        ("erlang", "term_to_iovec", 1) => bif!(external::term_to_iovec_1),
        ("erlang", "term_to_iovec", 2) => bif!(external::term_to_iovec_2),
        ("erlang", "external_size", 1) => bif!(external::external_size_1),
        ("erlang", "external_size", 2) => bif!(external::external_size_2),
        ("erlang", "binary_to_term", 1) => bif!(external::binary_to_term_1),
        ("erlang", "binary_to_term", 2) => bif!(external::binary_to_term_2),
        ("erts_debug", "dist_ext_to_term", 2) => {
            bif!(external::erts_debug_dist_ext_to_term_2)
        }
        // erl_bif_lists.c
        ("erlang", "++", 2) => bif!(erl_bif_lists::ebif_plusplus_2),
        ("erlang", "append", 2) => bif!(erl_bif_lists::append_2),
        ("erlang", "--", 2) => bif!(erl_bif_lists::ebif_minusminus_2),
        ("erlang", "subtract", 2) => bif!(erl_bif_lists::subtract_2),
        ("lists", "member", 2) => bif!(erl_bif_lists::lists_member_2),
        ("lists", "reverse", 2) => bif!(erl_bif_lists::lists_reverse_2),
        ("lists", "keymember", 3) => bif!(erl_bif_lists::lists_keymember_3),
        ("lists", "keysearch", 3) => bif!(erl_bif_lists::lists_keysearch_3),
        ("lists", "keyfind", 3) => bif!(erl_bif_lists::lists_keyfind_3),
        // erl_math.c
        ("math", "cos", 1) => bif!(erl_math::cos_1),
        ("math", "cosh", 1) => bif!(erl_math::cosh_1),
        ("math", "sin", 1) => bif!(erl_math::sin_1),
        ("math", "sinh", 1) => bif!(erl_math::sinh_1),
        ("math", "tan", 1) => bif!(erl_math::tan_1),
        ("math", "tanh", 1) => bif!(erl_math::tanh_1),
        ("math", "acos", 1) => bif!(erl_math::acos_1),
        ("math", "acosh", 1) => bif!(erl_math::acosh_1),
        ("math", "asin", 1) => bif!(erl_math::asin_1),
        ("math", "asinh", 1) => bif!(erl_math::asinh_1),
        ("math", "atan", 1) => bif!(erl_math::atan_1),
        ("math", "atanh", 1) => bif!(erl_math::atanh_1),
        ("math", "erf", 1) => bif!(erl_math::erf_1),
        ("math", "erfc", 1) => bif!(erl_math::erfc_1),
        ("math", "exp", 1) => bif!(erl_math::exp_1),
        ("math", "log", 1) => bif!(erl_math::log_1),
        ("math", "log2", 1) => bif!(erl_math::log2_1),
        ("math", "log10", 1) => bif!(erl_math::log10_1),
        ("math", "pow", 2) => bif!(erl_math::pow_2),
        ("math", "sqrt", 1) => bif!(erl_math::sqrt_1),
        ("math", "ceil", 1) => bif!(erl_math::ceil_1),
        ("math", "floor", 1) => bif!(erl_math::floor_1),
        ("math", "fmod", 2) => bif!(erl_math::fmod_2),
        ("math", "atan2", 2) => bif!(erl_math::atan2_2),
        // erl_bif_chksum.c
        ("erlang", "crc32", 1) => bif!(erl_bif_chksum::crc32_1),
        ("erlang", "crc32", 2) => bif!(erl_bif_chksum::crc32_2),
        ("erlang", "crc32_combine", 3) => bif!(erl_bif_chksum::crc32_combine_3),
        ("erlang", "adler32", 1) => bif!(erl_bif_chksum::adler32_1),
        ("erlang", "adler32", 2) => bif!(erl_bif_chksum::adler32_2),
        ("erlang", "adler32_combine", 3) => bif!(erl_bif_chksum::adler32_combine_3),
        ("erlang", "md5", 1) => bif!(erl_bif_chksum::md5_1),
        ("erlang", "md5_init", 0) => bif!(erl_bif_chksum::md5_init_0),
        ("erlang", "md5_update", 2) => bif!(erl_bif_chksum::md5_update_2),
        ("erlang", "md5_final", 1) => bif!(erl_bif_chksum::md5_final_1),
        // erl_bif_unique.c
        ("erlang", "make_ref", 0) => bif!(erl_bif_unique::make_ref_0),
        ("erlang", "unique_integer", 0) => bif!(erl_bif_unique::unique_integer_0),
        ("erlang", "unique_integer", 1) => bif!(erl_bif_unique::unique_integer_1),
        // erl_time_sup.c and its clock/calendar BIFs
        ("erlang", "monotonic_time", 0) => bif!(erl_time_sup::monotonic_time_0),
        ("erlang", "monotonic_time", 1) => bif!(erl_time_sup::monotonic_time_1),
        ("erlang", "system_time", 0) => bif!(erl_time_sup::system_time_0),
        ("erlang", "system_time", 1) => bif!(erl_time_sup::system_time_1),
        ("os", "system_time", 0) => bif!(erl_time_sup::os_system_time_0),
        ("os", "system_time", 1) => bif!(erl_time_sup::os_system_time_1),
        ("os", "perf_counter", 0) => bif!(erl_time_sup::os_perf_counter_0),
        ("erlang", "time_offset", 0) => bif!(erl_time_sup::time_offset_0),
        ("erlang", "time_offset", 1) => bif!(erl_time_sup::time_offset_1),
        ("erlang", "timestamp", 0) => bif!(erl_time_sup::timestamp_0),
        ("os", "timestamp", 0) => bif!(erl_time_sup::os_timestamp_0),
        ("erlang", "now", 0) => bif!(erl_time_sup::now_0),
        ("erlang", "time", 0) => bif!(erl_time_sup::time_0),
        ("erlang", "date", 0) => bif!(erl_time_sup::date_0),
        ("erlang", "localtime", 0) => bif!(erl_time_sup::localtime_0),
        ("erlang", "universaltime", 0) => bif!(erl_time_sup::universaltime_0),
        ("erlang", "localtime_to_universaltime", 2) => {
            bif!(erl_time_sup::localtime_to_universaltime_2)
        }
        ("erlang", "universaltime_to_localtime", 1) => {
            bif!(erl_time_sup::universaltime_to_localtime_1)
        }
        ("erlang", "universaltime_to_posixtime", 1) => {
            bif!(erl_time_sup::universaltime_to_posixtime_1)
        }
        ("erlang", "posixtime_to_universaltime", 1) => {
            bif!(erl_time_sup::posixtime_to_universaltime_1)
        }
        ("erts_internal", "time_unit", 0) => bif!(erl_time_sup::time_unit_0),
        ("erts_internal", "perf_counter_unit", 0) => {
            bif!(erl_time_sup::perf_counter_unit_0)
        }
        // erl_db.c
        ("ets", "insert", 2) => bif!(erl_db::ets_insert_2),
        ("ets", "insert_new", 2) => bif!(erl_db::ets_insert_new_2),
        ("ets", "lookup", 2) => bif!(erl_db::ets_lookup_2),
        ("erlang", "match_spec_test", 3) => bif!(erl_db::match_spec_test_3),
        ("erts_internal", "ets_lookup_binary_info", 2) => bif!(erl_db::ets_lookup_binary_info_2),
        ("erts_internal", "ets_raw_first", 1) => bif!(erl_db::ets_raw_first_1),
        ("erts_internal", "ets_raw_next", 2) => bif!(erl_db::ets_raw_next_2),
        ("erts_internal", "ets_super_user", 1) => bif!(erl_db::ets_super_user_1),
        ("ets", "new", 2) => bif!(erl_db::ets_new_2),
        ("ets", "whereis", 1) => bif!(erl_db::ets_whereis_1),
        ("ets", "rename", 2) => bif!(erl_db::ets_rename_2),
        ("ets", "info", 1) => bif!(erl_db::ets_info_1),
        ("ets", "info", 2) => bif!(erl_db::ets_info_2),
        ("ets", "delete", 1) => bif!(erl_db::ets_delete_1),
        ("ets", "delete", 2) => bif!(erl_db::ets_delete_2),
        ("ets", "internal_delete_all", 2) => bif!(erl_db::ets_internal_delete_all_2),
        ("ets", "setopts", 2) => bif!(erl_db::ets_setopts_2),
        ("ets", "member", 2) => bif!(erl_db::ets_member_2),
        ("ets", "take", 2) => bif!(erl_db::ets_take_2),
        ("ets", "slot", 2) => bif!(erl_db::ets_slot_2),
        ("ets", "first", 1) => bif!(erl_db::ets_first_1),
        ("ets", "first_lookup", 1) => bif!(erl_db::ets_first_lookup_1),
        ("ets", "last", 1) => bif!(erl_db::ets_last_1),
        ("ets", "last_lookup", 1) => bif!(erl_db::ets_last_lookup_1),
        ("ets", "next", 2) => bif!(erl_db::ets_next_2),
        ("ets", "next_lookup", 2) => bif!(erl_db::ets_next_lookup_2),
        ("ets", "prev", 2) => bif!(erl_db::ets_prev_2),
        ("ets", "prev_lookup", 2) => bif!(erl_db::ets_prev_lookup_2),
        ("ets", "safe_fixtable", 2) => bif!(erl_db::ets_safe_fixtable_2),
        ("ets", "delete_object", 2) => bif!(erl_db::ets_delete_object_2),
        ("ets", "give_away", 3) => bif!(erl_db::ets_give_away_3),
        ("ets", "select", 1) => bif!(erl_db::ets_select_1),
        ("ets", "select", 2) => bif!(erl_db::ets_select_2),
        ("ets", "select", 3) => bif!(erl_db::ets_select_3),
        ("ets", "select_reverse", 1) => bif!(erl_db::ets_select_reverse_1),
        ("ets", "select_reverse", 2) => bif!(erl_db::ets_select_reverse_2),
        ("ets", "select_reverse", 3) => bif!(erl_db::ets_select_reverse_3),
        ("ets", "match", 1) => bif!(erl_db::ets_match_1),
        ("ets", "match", 2) => bif!(erl_db::ets_match_2),
        ("ets", "match", 3) => bif!(erl_db::ets_match_3),
        ("ets", "match_object", 1) => bif!(erl_db::ets_match_object_1),
        ("ets", "match_object", 2) => bif!(erl_db::ets_match_object_2),
        ("ets", "match_object", 3) => bif!(erl_db::ets_match_object_3),
        ("ets", "match_spec_compile", 1) => bif!(erl_db::ets_match_spec_compile_1),
        ("ets", "is_compiled_ms", 1) => bif!(erl_db::ets_is_compiled_ms_1),
        ("ets", "internal_request_all", 0) => bif!(erl_db::ets_internal_request_all_0),
        ("ets", "match_spec_run_r", 3) => bif!(erl_db::ets_match_spec_run_r_3),
        ("ets", "select_count", 2) => bif!(erl_db::ets_select_count_2),
        ("ets", "internal_select_delete", 2) => bif!(erl_db::ets_internal_select_delete_2),
        ("ets", "select_replace", 2) => bif!(erl_db::ets_select_replace_2),
        ("ets", "lookup_element", 3) => bif!(erl_db::ets_lookup_element_3),
        ("ets", "lookup_element", 4) => bif!(erl_db::ets_lookup_element_4),
        ("ets", "update_element", 3) => bif!(erl_db::ets_update_element_3),
        ("ets", "update_element", 4) => bif!(erl_db::ets_update_element_4),
        ("ets", "update_counter", 3) => bif!(erl_db::ets_update_counter_3),
        ("ets", "update_counter", 4) => bif!(erl_db::ets_update_counter_4),
        // erl_bif_atomics.c
        ("erts_internal", "atomics_new", 2) => bif!(erl_bif_atomics::atomics_new_2),
        ("atomics", "put", 3) => bif!(erl_bif_atomics::atomics_put_3),
        ("atomics", "get", 2) => bif!(erl_bif_atomics::atomics_get_2),
        ("atomics", "add", 3) => bif!(erl_bif_atomics::atomics_add_3),
        ("atomics", "add_get", 3) => bif!(erl_bif_atomics::atomics_add_get_3),
        ("atomics", "exchange", 3) => bif!(erl_bif_atomics::atomics_exchange_3),
        ("atomics", "compare_exchange", 4) => {
            bif!(erl_bif_atomics::atomics_compare_exchange_4)
        }
        ("atomics", "info", 1) => bif!(erl_bif_atomics::atomics_info_1),
        // erl_bif_counters.c
        ("erts_internal", "counters_new", 1) => bif!(erl_bif_atomics::counters_new_1),
        ("erts_internal", "counters_get", 2) => bif!(erl_bif_atomics::counters_get_2),
        ("erts_internal", "counters_add", 3) => bif!(erl_bif_atomics::counters_add_3),
        ("erts_internal", "counters_put", 3) => bif!(erl_bif_atomics::counters_put_3),
        ("erts_internal", "counters_info", 1) => bif!(erl_bif_atomics::counters_info_1),
        // bif.c
        ("erlang", "phash", 2) => bif!(crate::natives::bif::phash_2),
        ("erlang", "phash2", 1) => bif!(bif_phash2::phash2_1),
        ("erlang", "phash2", 2) => bif!(bif_phash2::phash2_2),
        ("erlang", "atom_to_list", 1) => bif!(crate::natives::bif::atom_to_list_1),
        ("erlang", "list_to_atom", 1) => bif!(crate::natives::bif::list_to_atom_1),
        ("erlang", "list_to_existing_atom", 1) => {
            bif!(crate::natives::bif::list_to_existing_atom_1)
        }
        ("erlang", "float_to_list", 1) => bif!(crate::natives::bif::float_to_list_1),
        ("erlang", "float_to_list", 2) => bif!(crate::natives::bif::float_to_list_2),
        ("erlang", "float_to_binary", 1) => bif!(crate::natives::bif::float_to_binary_1),
        ("erlang", "float_to_binary", 2) => bif!(crate::natives::bif::float_to_binary_2),
        ("erlang", "list_to_float", 1) => bif!(crate::natives::bif::list_to_float),
        ("erlang", "binary_to_float", 1) => bif!(crate::natives::bif::binary_to_float),
        ("erlang", "integer_to_binary", 1) => {
            bif!(crate::natives::bif::integer_to_binary_1)
        }
        ("erlang", "integer_to_binary", 2) => {
            bif!(crate::natives::bif::integer_to_binary_2)
        }
        ("erlang", "error", 2) => bif!(crate::natives::bif::error_2),
        ("erlang", "error", 3) => bif!(crate::natives::bif::error_3),
        ("erlang", "is_builtin", 3) => bif!(crate::natives::bif::is_builtin_3),
        ("erts_internal", "cmp_term", 2) => bif!(crate::natives::bif::cmp_term_2),
        ("erts_debug", "copy_shared", 2) => bif!(beam_debug::erts_debug_copy_shared_2),
        ("erts_debug", "flat_size", 1) => bif!(crate::natives::erts_debug::flat_size_1),
        ("erts_debug", "same", 2) => bif!(crate::natives::erts_debug::same_2),
        ("erts_debug", "dirty", 3) => bif!(crate::natives::erts_debug::erts_debug_dirty_3),
        ("erts_debug", "dirty_cpu", 2) => {
            bif!(crate::natives::erl_dirty_bif_wrap::schedule_dirty_cpu_erts_debug_dirty_cpu_2)
        }
        ("erts_debug", "dirty_io", 2) => {
            bif!(crate::natives::erl_dirty_bif_wrap::schedule_dirty_io_erts_debug_dirty_io_2)
        }
        // beam_debug.c
        ("erts_debug", "size_shared", 1) => bif!(beam_debug::erts_debug_size_shared_1),
        ("erts_debug", "unaligned_bitstring", 2) => {
            bif!(beam_debug::erts_debug_unaligned_bitstring_2)
        }
        ("erts_debug", "instructions", 0) => bif!(beam_debug::erts_debug_instructions_0),
        ("erts_debug", "disassemble", 1) => bif!(beam_debug::erts_debug_disassemble_1),
        ("erts_debug", "interpreter_size", 0) => {
            bif!(beam_debug::erts_debug_interpreter_size_0)
        }
        ("unicode", "bin_is_7bit", 1) => bif!(crate::natives::erl_unicode_atom::bin_is_7bit_1),
        ("erlang", "hd", 1) => bif!(crate::natives::bif::hd_1),
        ("erlang", "tl", 1) => bif!(crate::natives::bif::tl_1),
        ("erlang", "element", 2) => bif!(crate::natives::bif::element_2),
        ("erlang", "setelement", 3) => bif!(crate::natives::bif::setelement_3),
        ("erlang", "tuple_size", 1) => bif!(crate::natives::bif::tuple_size_1),
        ("erlang", "error", 1) => bif!(crate::natives::bif::error_1),
        ("erlang", "nif_error", 1) => bif!(crate::natives::bif::nif_error_1),
        ("erlang", "nif_error", 2) => bif!(crate::natives::bif::nif_error_2),
        ("erlang", "exit", 1) => bif!(crate::natives::bif::exit_1),
        ("erlang", "throw", 1) => bif!(crate::natives::bif::throw_1),
        ("erlang", "raise", 3) => bif!(crate::natives::bif::raise_3),
        ("erlang", "tuple_to_list", 1) => bif!(crate::natives::bif::tuple_to_list_1),
        ("erlang", "list_to_tuple", 1) => bif!(crate::natives::bif::list_to_tuple_1),
        ("erlang", "make_tuple", 2) => bif!(crate::natives::bif::make_tuple_2),
        ("erlang", "make_tuple", 3) => bif!(crate::natives::bif::make_tuple_3),
        ("erlang", "append_element", 2) => bif!(crate::natives::bif::append_element_2),
        ("erlang", "delete_element", 2) => bif!(crate::natives::bif::delete_element_2),
        ("erlang", "insert_element", 3) => bif!(crate::natives::bif::insert_element_3),
        // erl_map.c
        ("maps", "put", 3) => bif!(erl_map::maps_put_3),
        ("maps", "update", 3) => bif!(erl_map::maps_update_3),
        ("maps", "remove", 2) => bif!(erl_map::maps_remove_2),
        ("maps", "take", 2) => bif!(erl_map::maps_take_2),
        ("erlang", "map_size", 1) => bif!(erl_map::map_size_1),
        ("erlang", "map_get", 2) => bif!(erl_map::map_get_2),
        ("erlang", "is_map_key", 2) => bif!(erl_map::is_map_key_2),
        ("maps", "from_list", 1) => bif!(erl_map::maps_from_list_1),
        ("maps", "from_keys", 2) => bif!(erl_map::maps_from_keys_2),
        ("maps", "keys", 1) => bif!(erl_map::maps_keys_1),
        ("maps", "values", 1) => bif!(erl_map::maps_values_1),
        ("maps", "merge", 2) => bif!(erl_map::maps_merge_2),
        ("maps", "find", 2) => bif!(erl_map::maps_find_2),
        ("maps", "get", 2) => bif!(erl_map::maps_get_2),
        ("maps", "is_key", 2) => bif!(erl_map::maps_is_key_2),
        ("erts_debug", "map_info", 1) => bif!(erl_map::erts_debug_map_info_1),
        ("erts_internal", "map_to_tuple_keys", 1) => {
            bif!(erl_map::erts_internal_map_to_tuple_keys_1)
        }
        ("erts_internal", "term_type", 1) => bif!(erl_map::erts_internal_term_type_1),
        ("erts_internal", "map_hashmap_children", 1) => {
            bif!(erl_map::erts_internal_map_hashmap_children_1)
        }
        ("erts_internal", "map_next", 3) => bif!(erl_map::erts_internal_map_next_3),
        // binary.c
        ("erlang", "binary_to_list", 1) => bif!(binary::binary_to_list_1),
        ("erlang", "binary_to_list", 3) => bif!(binary::binary_to_list_3),
        ("erlang", "bitstring_to_list", 1) => bif!(binary::bitstring_to_list_1),
        ("erlang", "split_binary", 2) => bif!(binary::split_binary_2),
        // erl_bif_binary.c
        ("binary", "compile_pattern", 1) => bif!(erl_bif_binary::binary_compile_pattern_1),
        ("binary", "match", 2) => bif!(erl_bif_binary::binary_match_2),
        ("binary", "match", 3) => bif!(erl_bif_binary::binary_match_3),
        ("binary", "matches", 2) => bif!(erl_bif_binary::binary_matches_2),
        ("binary", "matches", 3) => bif!(erl_bif_binary::binary_matches_3),
        ("binary", "split", 2) => bif!(erl_bif_binary::binary_split_2),
        ("binary", "split", 3) => bif!(erl_bif_binary::binary_split_3),
        ("binary", "first", 1) => bif!(erl_bif_binary::binary_first_1),
        ("binary", "last", 1) => bif!(erl_bif_binary::binary_last_1),
        ("binary", "at", 2) => bif!(erl_bif_binary::binary_at_2),
        ("binary", "referenced_byte_size", 1) => {
            bif!(erl_bif_binary::binary_referenced_byte_size_1)
        }
        ("binary", "longest_common_prefix", 1) => {
            bif!(erl_bif_binary::binary_longest_common_prefix_1)
        }
        ("binary", "longest_common_suffix", 1) => {
            bif!(erl_bif_binary::binary_longest_common_suffix_1)
        }
        ("binary", "encode_unsigned", 1) => bif!(erl_bif_binary::binary_encode_unsigned_1),
        ("binary", "encode_unsigned", 2) => bif!(erl_bif_binary::binary_encode_unsigned_2),
        ("binary", "decode_unsigned", 1) => bif!(erl_bif_binary::binary_decode_unsigned_1),
        ("binary", "decode_unsigned", 2) => bif!(erl_bif_binary::binary_decode_unsigned_2),
        ("binary", "copy", 1) => bif!(erl_bif_binary::binary_copy_1),
        ("binary", "copy", 2) => bif!(erl_bif_binary::binary_copy_2),
        // erl_unicode.c
        ("unicode", "characters_to_binary", 2) => {
            bif!(erl_unicode::unicode_characters_to_binary_2)
        }
        ("unicode", "characters_to_list", 2) => {
            bif!(erl_unicode::unicode_characters_to_list_2)
        }
        ("prim_file", "internal_name2native", 1) => {
            bif!(erl_unicode::prim_file_internal_name2native_1)
        }
        ("prim_file", "internal_native2name", 1) => {
            bif!(erl_unicode::prim_file_internal_native2name_1)
        }
        ("prim_file", "internal_normalize_utf8", 1) => {
            bif!(erl_unicode::prim_file_internal_normalize_utf8_1)
        }
        ("prim_file", "is_translatable", 1) => bif!(erl_unicode::prim_file_is_translatable_1),
        ("file", "native_name_encoding", 0) => bif!(erl_unicode::file_native_name_encoding_0),
        ("io", "printable_range", 0) => bif!(erl_unicode::io_printable_range_0),
        // erl_iolist.c
        ("erlang", "iolist_size", 1) => bif!(erl_iolist::iolist_size_1),
        ("erlang", "list_to_binary", 1) => bif!(erl_iolist::list_to_binary_1),
        ("binary", "list_to_bin", 1) => bif!(erl_iolist::binary_list_to_bin_1),
        ("erlang", "iolist_to_binary", 1) => bif!(erl_iolist::iolist_to_binary_1),
        ("erlang", "list_to_bitstring", 1) => bif!(erl_iolist::list_to_bitstring_1),
        ("erlang", "iolist_to_iovec", 1) => bif!(erl_iolist::iolist_to_iovec_1),
        // erl_bif_guard.c
        ("erlang", "size", 1) => bif!(erl_bif_guard::size_1),
        ("erlang", "is_integer", 3) => bif!(erl_bif_guard::is_integer_3),
        ("erlang", "length", 1) => bif!(erl_bif_guard::length_1),
        ("erlang", "min", 2) => bif!(erl_bif_guard::min_2),
        ("erlang", "max", 2) => bif!(erl_bif_guard::max_2),
        ("erlang", "abs", 1) => bif!(erl_bif_guard::abs_1),
        ("erlang", "float", 1) => bif!(erl_bif_guard::float_1),
        ("erlang", "trunc", 1) => bif!(erl_bif_guard::trunc_1),
        ("erlang", "round", 1) => bif!(erl_bif_guard::round_1),
        ("erlang", "ceil", 1) => bif!(erl_bif_guard::ceil_1),
        ("erlang", "floor", 1) => bif!(erl_bif_guard::floor_1),
        // erl_bif_op.c
        ("erlang", "and", 2) => bif!(erl_bif_op::and_2),
        ("erlang", "or", 2) => bif!(erl_bif_op::or_2),
        ("erlang", "xor", 2) => bif!(erl_bif_op::xor_2),
        ("erlang", "not", 1) => bif!(erl_bif_op::not_1),
        ("erlang", ">", 2) => bif!(erl_bif_op::sgt_2),
        ("erlang", ">=", 2) => bif!(erl_bif_op::sge_2),
        ("erlang", "<", 2) => bif!(erl_bif_op::slt_2),
        ("erlang", "=<", 2) => bif!(erl_bif_op::sle_2),
        ("erlang", "=:=", 2) => bif!(erl_bif_op::seq_2),
        ("erlang", "==", 2) => bif!(erl_bif_op::seqeq_2),
        ("erlang", "=/=", 2) => bif!(erl_bif_op::sneq_2),
        ("erlang", "/=", 2) => bif!(erl_bif_op::sneqeq_2),
        ("erlang", "is_atom", 1) => bif!(erl_bif_op::is_atom_1),
        ("erlang", "is_list", 1) => bif!(erl_bif_op::is_list_1),
        ("erlang", "is_tuple", 1) => bif!(erl_bif_op::is_tuple_1),
        ("erlang", "is_float", 1) => bif!(erl_bif_op::is_float_1),
        ("erlang", "is_integer", 1) => bif!(erl_bif_op::is_integer_1),
        ("erlang", "is_number", 1) => bif!(erl_bif_op::is_number_1),
        ("erlang", "is_pid", 1) => bif!(erl_bif_op::is_pid_1),
        ("erlang", "is_port", 1) => bif!(erl_bif_op::is_port_1),
        ("erlang", "is_reference", 1) => bif!(erl_bif_op::is_reference_1),
        ("erlang", "is_binary", 1) => bif!(erl_bif_op::is_binary_1),
        ("erlang", "is_bitstring", 1) => bif!(erl_bif_op::is_bitstring_1),
        ("erlang", "is_function", 1) => bif!(erl_bif_op::is_function_1),
        ("erlang", "is_function", 2) => bif!(erl_bif_op::is_function_2),
        ("erlang", "is_boolean", 1) => bif!(erl_bif_op::is_boolean_1),
        ("erlang", "is_record", 1) => bif!(erl_bif_op::is_record_1),
        ("erlang", "is_record", 2) => bif!(erl_bif_op::is_record_2),
        ("erlang", "is_record", 3) => bif!(erl_bif_op::is_record_3),
        ("erlang", "is_map", 1) => bif!(erl_bif_op::is_map_1),
        // erl_arith.c
        ("erlang", "+", 1) => bif!(erl_arith::plus_1),
        ("erlang", "+", 2) => bif!(erl_arith::add_2),
        ("erlang", "-", 1) => bif!(erl_arith::neg_1),
        ("erlang", "-", 2) => bif!(erl_arith::sub_2),
        ("erlang", "*", 2) => bif!(erl_arith::mul_2),
        ("erlang", "/", 2) => bif!(erl_arith::fdiv_2),
        ("erlang", "div", 2) => bif!(erl_arith::int_div_2),
        ("erlang", "rem", 2) => bif!(erl_arith::rem_2),
        ("erlang", "band", 2) => bif!(erl_arith::band_2),
        ("erlang", "bor", 2) => bif!(erl_arith::bor_2),
        ("erlang", "bxor", 2) => bif!(erl_arith::bxor_2),
        ("erlang", "bsl", 2) => bif!(erl_arith::bsl_2),
        ("erlang", "bsr", 2) => bif!(erl_arith::bsr_2),
        ("erlang", "bnot", 1) => bif!(erl_arith::bnot_1),
        ("erlang", "integer_to_list", 1) => bif!(erl_arith::integer_to_list_1),
        ("erlang", "integer_to_list", 2) => bif!(erl_arith::integer_to_list_2),
        ("erts_internal", "list_to_integer", 2) => bif!(erl_arith::list_to_integer_2),
        ("erts_internal", "binary_to_integer", 2) => bif!(erl_arith::binary_to_integer_2),
        ("string", "list_to_float", 1) => bif!(crate::natives::bif::string_list_to_float_1),
        ("erts_internal", "dirty_process_handle_signals", 1) => {
            bif!(erl_proc_sig_queue::dirty_process_handle_signals_1)
        }
        // erl_bif_ddll.c
        ("erl_ddll", "try_load", 3) => bif!(erl_bif_ddll::try_load_3),
        ("erl_ddll", "try_unload", 2) => bif!(erl_bif_ddll::try_unload_2),
        ("erl_ddll", "loaded_drivers", 0) => bif!(erl_bif_ddll::loaded_drivers_0),
        ("erl_ddll", "info", 2) => bif!(erl_bif_ddll::info_2),
        ("erl_ddll", "monitor", 2) => bif!(erl_bif_ddll::monitor_2),
        ("erl_ddll", "demonitor", 1) => bif!(erl_bif_ddll::demonitor_1),
        ("erl_ddll", "format_error_int", 1) => bif!(erl_bif_ddll::format_error_int_1),
        // erl_process_dict.c
        ("erlang", "get", 0) => bif!(erl_process_dict::get_0),
        ("erlang", "get", 1) => bif!(erl_process_dict::get_1),
        ("erlang", "get_keys", 0) => bif!(erl_process_dict::get_keys_0),
        ("erlang", "get_keys", 1) => bif!(erl_process_dict::get_keys_1),
        ("erlang", "put", 2) => bif!(erl_process_dict::put_2),
        ("erlang", "erase", 0) => bif!(erl_process_dict::erase_0),
        ("erlang", "erase", 1) => bif!(erl_process_dict::erase_1),
        // erl_bif_os.c
        ("os", "env", 0) => bif!(crate::natives::erl_bif_os::env_0),
        ("os", "getpid", 0) => bif!(crate::natives::erl_bif_os::getpid_0),
        ("os", "getenv", 1) => bif!(crate::natives::erl_bif_os::getenv_1),
        ("os", "putenv", 2) => bif!(crate::natives::erl_bif_os::putenv_2),
        ("os", "unsetenv", 1) => bif!(crate::natives::erl_bif_os::unsetenv_1),
        ("os", "set_signal", 2) => bif!(crate::natives::erl_bif_os::set_signal_2),
        ("erlang", "atom_to_binary", 2) => bif!(crate::natives::erl_unicode_atom::atom_to_binary_2),
        ("erlang", "binary_to_atom", 2) => bif!(crate::natives::erl_unicode_atom::binary_to_atom_2),
        ("erlang", "binary_to_existing_atom", 2) => {
            bif!(crate::natives::erl_unicode_atom::binary_to_existing_atom_2)
        }
        ("erlang", "byte_size", 1) => bif!(erl_bif_guard::byte_size_1),
        ("erlang", "bit_size", 1) => bif!(erl_bif_guard::bit_size_1),
        ("erlang", "binary_part", 2) | ("binary", "part", 2) => {
            bif!(erl_bif_binary::binary_part_2)
        }
        ("erlang", "binary_part", 3) | ("binary", "part", 3) => {
            bif!(erl_bif_binary::binary_part_3)
        }
        // These were `light_dispatch` → `invoke_dispatch_bif` (Native, no process BIF).
        ("erlang", "node", 0) => bif!(crate::dist::node_0),
        ("erlang", "node", 1) => bif!(crate::dist::node_1),
        ("persistent_term", "get", 0) => bif!(crate::natives::sys::persistent_term_get_0),
        ("persistent_term", "get", 1) => bif!(crate::natives::sys::persistent_term_get_1),
        ("persistent_term", "get", 2) => bif!(crate::natives::sys::persistent_term_get_2),
        // erl_bif_persistent.c
        ("persistent_term", "put", 2) => bif!(crate::natives::sys::persistent_term_put_2),
        ("persistent_term", "put_new", 2) => bif!(crate::natives::sys::persistent_term_put_new_2),
        ("persistent_term", "erase", 1) => bif!(crate::natives::sys::persistent_term_erase_1),
        ("persistent_term", "info", 0) => bif!(crate::natives::sys::persistent_term_info_0),
        ("erts_internal", "erase_persistent_terms", 0) => {
            bif!(crate::natives::sys::erase_persistent_terms_0)
        }
        // bif.c
        ("erlang", "hibernate", 3) => bif!(crate::natives::bif::hibernate_3),
        ("erlang", "monitor", 2) => bif!(crate::natives::bif::monitor_2),
        ("erlang", "monitor", 3) => bif!(crate::natives::bif::monitor_3),
        ("erlang", "demonitor", 1) => bif!(crate::natives::bif::demonitor_1),
        ("erlang", "demonitor", 2) => bif!(crate::natives::bif::demonitor_2),
        ("erlang", "self", 0) => bif!(crate::natives::bif::self_0),
        ("erlang", "group_leader", 0) => bif!(crate::natives::bif::group_leader_0),
        ("erts_internal", "group_leader", 2) => {
            bif!(crate::natives::bif::erts_internal_group_leader_2)
        }
        ("erlang", "process_flag", 2) => bif!(crate::natives::bif::process_flag_2),
        ("erts_internal", "process_flag", 3) => {
            bif!(crate::natives::bif::erts_internal_process_flag_3)
        }
        ("erts_internal", "group_leader", 3) => {
            bif!(crate::natives::bif::erts_internal_group_leader_3)
        }
        ("erlang", "pid_to_list", 1) => bif!(crate::natives::bif::pid_to_list_1),
        ("erlang", "ref_to_list", 1) => bif!(crate::natives::bif::ref_to_list_1),
        ("erlang", "port_to_list", 1) => bif!(crate::natives::bif::port_to_list_1),
        ("erlang", "fun_to_list", 1) => bif!(crate::natives::bif::fun_to_list_1),
        ("erlang", "list_to_port", 1) => bif!(crate::natives::bif::list_to_port_1),
        ("erlang", "list_to_ref", 1) => bif!(crate::natives::bif::list_to_ref_1),
        ("erlang", "!", 2) => bif!(crate::natives::bif::ebif_bang_2),
        ("erlang", "send", 2) => bif!(crate::natives::bif::send_2),
        ("erlang", "send", 3) => bif!(crate::natives::bif::send_3),
        ("erlang", "link", 1) => bif!(crate::natives::bif::link_1),
        ("erlang", "link", 2) => bif!(crate::natives::bif::link_2),
        ("erlang", "unlink", 1) => bif!(crate::natives::bif::unlink_1),
        ("erlang", "exit", 2) => bif!(crate::natives::bif::exit_2),
        ("erlang", "exit", 3) => bif!(crate::natives::bif::exit_3),
        ("erlang", "exit_signal", 2) => bif!(crate::natives::bif::exit_signal_2),
        ("erlang", "exit_signal", 3) => bif!(crate::natives::bif::exit_signal_3),
        ("erlang", "spawn", 3) => bif!(crate::natives::bif::spawn_3),
        // beam_bif_load.c
        ("erlang", "loaded", 0) => bif!(crate::natives::beam_bif_load::loaded_0),
        ("erlang", "pre_loaded", 0) => bif!(crate::natives::beam_bif_load::pre_loaded_0),
        ("erlang", "module_loaded", 1) => bif!(crate::natives::beam_bif_load::module_loaded_1),
        ("erlang", "check_old_code", 1) => bif!(crate::natives::beam_bif_load::check_old_code_1),
        ("erlang", "call_on_load_function", 1) => {
            bif!(crate::natives::beam_bif_load::call_on_load_function_1)
        }
        ("erlang", "function_exported", 3) => bif!(crate::natives::bif::function_exported_3),
        ("erlang", "list_to_pid", 1) => bif!(crate::natives::bif::list_to_pid_1),
        ("erts_internal", "garbage_collect", 1) => {
            bif!(crate::natives::bif::erts_internal_garbage_collect_1)
        }
        ("erlang", "dt_put_tag", 1) => bif!(crate::natives::bif::dt_put_tag_1),
        ("erlang", "dt_get_tag", 0) => bif!(crate::natives::bif::dt_get_tag_0),
        ("erlang", "dt_get_tag_data", 0) => bif!(crate::natives::bif::dt_get_tag_data_0),
        ("erlang", "dt_prepend_vm_tag_data", 1) => {
            bif!(crate::natives::bif::dt_prepend_vm_tag_data_1)
        }
        ("erlang", "dt_append_vm_tag_data", 1) => {
            bif!(crate::natives::bif::dt_append_vm_tag_data_1)
        }
        ("erlang", "dt_spread_tag", 1) => bif!(crate::natives::bif::dt_spread_tag_1),
        ("erlang", "dt_restore_tag", 1) => bif!(crate::natives::bif::dt_restore_tag_1),
        // erl_init.c
        ("erts_internal", "spawn_system_process", 3) => {
            bif!(crate::natives::erl_init::erts_internal_spawn_system_process_3)
        }
        ("erlang", "spawn_link", 3) => bif!(crate::natives::bif::spawn_link_3),
        ("erlang", "spawn_opt", 4) => bif!(crate::natives::bif::spawn_opt_4),
        ("erts_internal", "spawn_request", 4) => {
            bif!(crate::natives::bif::erts_internal_spawn_request_4)
        }
        ("erlang", "spawn_request_abandon", 1) => {
            bif!(crate::natives::bif::spawn_request_abandon_1)
        }
        ("erlang", "alias", 1) => bif!(crate::natives::bif::alias_1),
        ("erlang", "unalias", 1) => bif!(crate::natives::bif::unalias_1),
        // erl_hl_timer.c
        ("erlang", "send_after", 3) => bif!(erl_hl_timer::send_after_3),
        ("erlang", "send_after", 4) => bif!(erl_hl_timer::send_after_4),
        ("erlang", "start_timer", 3) => bif!(erl_hl_timer::start_timer_3),
        ("erlang", "start_timer", 4) => bif!(erl_hl_timer::start_timer_4),
        ("erlang", "cancel_timer", 1) => bif!(erl_hl_timer::cancel_timer_1),
        ("erlang", "cancel_timer", 2) => bif!(erl_hl_timer::cancel_timer_2),
        ("erlang", "read_timer", 1) => bif!(erl_hl_timer::read_timer_1),
        ("erlang", "read_timer", 2) => bif!(erl_hl_timer::read_timer_2),
        ("erlang", "has_prepared_code_on_load", 1) => {
            bif!(crate::natives::code::has_prepared_code_on_load_1)
        }
        ("erts_internal", "prepare_loading", 2) => {
            bif!(crate::natives::code::erts_internal_prepare_loading_2)
        }
        ("erlang", "finish_loading", 1) => bif!(crate::natives::code::finish_loading_1),
        ("erlang", "delete_module", 1) => bif!(crate::natives::code::delete_module_1),
        ("erts_internal", "purge_module", 2) => {
            bif!(crate::natives::code::erts_internal_purge_module_2)
        }
        ("erts_internal", "check_process_code", 1) => {
            bif!(crate::natives::code::erts_internal_check_process_code_1)
        }
        ("erts_internal", "check_dirty_process_code", 2) => {
            bif!(crate::natives::code::erts_internal_check_dirty_process_code_2)
        }
        ("erlang", "finish_after_on_load", 2) => {
            bif!(crate::natives::code::finish_after_on_load_2)
        }
        ("erts_internal", "beamfile_chunk", 2) => {
            bif!(crate::natives::code::erts_internal_beamfile_chunk_2)
        }
        ("erts_internal", "beamfile_module_md5", 1) => {
            bif!(crate::natives::code::erts_internal_beamfile_module_md5_1)
        }
        ("code", "get_debug_info", 1) => bif!(crate::natives::code::code_get_debug_info_1),
        ("erts_literal_area_collector", "send_copy_request", 3) => {
            bif!(crate::natives::code::erts_literal_area_collector_send_copy_request_3)
        }
        ("erts_literal_area_collector", "release_area_switch", 0) => {
            bif!(crate::natives::code::erts_literal_area_collector_release_area_switch_0)
        }
        ("erlang", "load_nif", 2) => bif!(crate::natives::nif::load_nif_2),
        ("erlang", "nodes", 0) => bif!(crate::natives::node::nodes_0),
        ("erlang", "nodes", 2) => bif!(crate::natives::node::nodes_2),
        ("erlang", "halt", 2) => bif!(crate::natives::node::halt_2),
        // bif.c
        ("erlang", "system_flag", 2) => bif!(crate::natives::sys::system_flag_2),
        ("erlang", "display", 1) => bif!(crate::natives::sys::display_1),
        ("erlang", "display_string", 2) => {
            bif!(crate::natives::erl_dirty_bif_wrap::schedule_dirty_cpu_display_string_2)
        }
        ("erts_internal", "term_to_string", 2) => bif!(crate::natives::sys::term_to_string_2),
        ("erts_internal", "scheduler_wall_time", 1) => {
            bif!(crate::natives::sys::scheduler_wall_time_1)
        }
        ("erts_internal", "processes_next", 1) => bif!(crate::natives::proc::processes_next_1),
        // erl_bif_port.c
        ("erts_internal", "open_port", 2) => {
            bif!(crate::natives::erl_bif_port::erts_internal_open_port_2)
        }
        ("erts_internal", "port_command", 3) => {
            bif!(crate::natives::erl_bif_port::erts_internal_port_command_3)
        }
        ("erts_internal", "port_call", 3) => {
            bif!(crate::natives::erl_bif_port::erts_internal_port_call_3)
        }
        ("erts_internal", "port_control", 3) => {
            bif!(crate::natives::erl_bif_port::erts_internal_port_control_3)
        }
        ("erts_internal", "port_close", 1) => {
            bif!(crate::natives::erl_bif_port::erts_internal_port_close_1)
        }
        ("erts_internal", "port_connect", 2) => {
            bif!(crate::natives::erl_bif_port::erts_internal_port_connect_2)
        }
        ("erts_internal", "port_info", 1) => {
            bif!(crate::natives::erl_bif_port::erts_internal_port_info_1)
        }
        ("erts_internal", "port_info", 2) => {
            bif!(crate::natives::erl_bif_port::erts_internal_port_info_2)
        }
        ("erlang", "port_set_data", 2) => bif!(crate::natives::erl_bif_port::port_set_data_2),
        ("erlang", "port_get_data", 1) => bif!(crate::natives::erl_bif_port::port_get_data_1),
        ("erlang", "decode_packet", 3) => bif!(crate::natives::erl_bif_port::decode_packet_3),
        // erl_process.c
        ("erts_internal", "suspend_process", 2) => {
            bif!(crate::natives::erl_process::erts_internal_suspend_process_2)
        }
        ("erlang", "resume_process", 1) => bif!(crate::natives::erl_process::resume_process_1),
        ("erts_internal", "is_process_executing_dirty", 1) => {
            bif!(crate::natives::erl_process::erts_internal_is_process_executing_dirty_1)
        }
        ("erts_internal", "no_aux_work_threads", 0) => {
            bif!(crate::natives::erl_process::erts_internal_no_aux_work_threads_0)
        }
        ("erts_internal", "request_system_task", 3) => {
            bif!(crate::natives::erl_process::erts_internal_request_system_task_3)
        }
        ("erts_internal", "request_system_task", 4) => {
            bif!(crate::natives::erl_process::erts_internal_request_system_task_4)
        }
        // dist.c
        ("erts_internal", "dist_spawn_request", 4) => {
            bif!(crate::natives::erl_bif_dist::erts_internal_dist_spawn_request_4)
        }
        ("erlang", "nodes", 1) => bif!(crate::natives::node::nodes_1),
        ("erlang", "setnode", 2) => bif!(crate::natives::node::setnode_2),
        ("erlang", "monitor_node", 2) => bif!(crate::natives::node::monitor_node_2),
        ("erlang", "monitor_node", 3) => bif!(crate::natives::node::monitor_node_3),
        ("erlang", "dist_get_stat", 1) => bif!(crate::dist::dist_get_stat_1),
        ("erlang", "dist_ctrl_get_data", 1) => {
            bif!(crate::natives::erl_bif_dist::dist_ctrl_get_data_1)
        }
        ("erlang", "dist_ctrl_put_data", 2) => {
            bif!(crate::natives::erl_bif_dist::dist_ctrl_put_data_2)
        }
        ("erlang", "dist_ctrl_get_opt", 2) => bif!(crate::dist::dist_ctrl_get_opt_2),
        ("erlang", "dist_ctrl_set_opt", 3) => bif!(crate::dist::dist_ctrl_set_opt_3),
        ("erlang", "dist_ctrl_input_handler", 2) => {
            bif!(crate::dist::dist_ctrl_input_handler_2)
        }
        ("erlang", "dist_ctrl_get_data_notification", 1) => {
            bif!(crate::dist::dist_ctrl_get_data_notification_1)
        }
        ("erts_internal", "get_dflags", 0) => bif!(crate::dist::erts_internal_get_dflags_0),
        ("erts_internal", "get_creation", 0) => {
            bif!(crate::dist::erts_internal_get_creation_0)
        }
        ("erts_internal", "new_connection", 1) => {
            bif!(crate::dist::erts_internal_new_connection_1)
        }
        ("erts_internal", "abort_pending_connection", 2) => {
            bif!(crate::dist::erts_internal_abort_pending_connection_2)
        }
        ("erts_internal", "create_dist_channel", 3) => {
            bif!(crate::dist::erts_internal_create_dist_channel_3)
        }
        ("net_kernel", "dflag_unicode_io", 1) => {
            bif!(crate::dist::net_kernel_dflag_unicode_io_1)
        }
        // erl_bif_trace.c
        ("erlang", "seq_trace", 2) => bif!(crate::natives::erl_bif_trace::seq_trace_2),
        ("erlang", "seq_trace_info", 1) => bif!(crate::natives::erl_bif_trace::seq_trace_info_1),
        ("erlang", "seq_trace_print", 1) => {
            bif!(crate::natives::erl_bif_trace::seq_trace_print_1)
        }
        ("erlang", "seq_trace_print", 2) => {
            bif!(crate::natives::erl_bif_trace::seq_trace_print_2)
        }
        ("erlang", "system_profile", 0) => {
            bif!(crate::natives::erl_bif_trace::system_profile_0)
        }
        ("erlang", "system_profile", 2) => {
            bif!(crate::natives::erl_bif_trace::system_profile_2)
        }
        ("erlang", "trace_info", 2) => bif!(crate::natives::erl_bif_trace::trace_info_2),
        ("erts_internal", "trace", 3) => {
            bif!(crate::natives::erl_bif_trace::erts_internal_trace_3)
        }
        ("erts_internal", "trace", 4) => {
            bif!(crate::natives::erl_bif_trace::erts_internal_trace_4)
        }
        ("erts_internal", "trace_pattern", 3) => {
            bif!(crate::natives::erl_bif_trace::erts_internal_trace_pattern_3)
        }
        ("erts_internal", "trace_pattern", 4) => {
            bif!(crate::natives::erl_bif_trace::erts_internal_trace_pattern_4)
        }
        ("erts_internal", "trace_info", 3) => {
            bif!(crate::natives::erl_bif_trace::erts_internal_trace_info_3)
        }
        ("erts_internal", "system_monitor", 1) => {
            bif!(crate::natives::erl_bif_trace::erts_internal_system_monitor_1)
        }
        ("erts_internal", "system_monitor", 3) => {
            bif!(crate::natives::erl_bif_trace::erts_internal_system_monitor_3)
        }
        ("erts_internal", "trace_session_create", 3) => {
            bif!(crate::natives::erl_bif_trace::erts_internal_trace_session_create_3)
        }
        ("erts_internal", "trace_session_destroy", 1) => {
            bif!(crate::natives::erl_bif_trace::erts_internal_trace_session_destroy_1)
        }
        ("erlang", "trace_delivered", 1) => {
            bif!(crate::natives::erl_bif_trace::trace_delivered_1)
        }
        ("erts_trace_cleaner", "check", 0) => {
            bif!(crate::natives::erl_bif_trace::erts_trace_cleaner_check_0)
        }
        ("erts_trace_cleaner", "send_trace_clean_signal", 1) => {
            bif!(crate::natives::erl_bif_trace::erts_trace_cleaner_send_trace_clean_signal_1)
        }
        _ => return None,
    };
    Some(func)
}

/// `erts_init_trap_export` users: the hidden trap exports (`bif_number` -1) whose
/// `trampoline.bif.address` is a BIF function. The export is entered in no export table.
// Port of erts/emulator/beam/bif.c (erts_init_trap_export) and its callers
// (erl_bif_chksum.c erts_init_bif_chksum, erl_map.c erts_init_map, erl_bif_guard.c
// erts_init_bif_guard), OTP-29.1.1. erts calls it once per export at boot; the function is
// fixed here when the export is created.
pub(crate) fn trap_function(module: &str, function: &str, arity: u8) -> Option<usize> {
    Some(match (module, function, arity) {
        ("erlang", "bif_handle_signals_return", 2) => {
            bif!(crate::natives::sys::bif_handle_signals_return_2)
        }
        // Port of erts/emulator/beam/bif.c:5531-5536 (erts_init_bif), OTP-29.1.1.
        ("erlang", "bif_return_trap", 2) => bif!(crate::natives::sys::bif_return_trap_2),
        ("erlang", "re_run_trap", 3) => bif!(erl_bif_re::re_run_trap_3),
        ("erlang", "ptab_list_continue", 2) => bif!(erl_ptab::ptab_list_continue_2),
        ("erlang", "md5_trap", 2) => bif!(erl_bif_chksum::md5_trap_2),
        ("erts_internal", "dsend_continue_trap", 1) => {
            bif!(crate::natives::bif::dsend_continue_trap_1)
        }
        ("maps", "merge_trap", 1) => bif!(erl_map::maps_merge_trap_1),
        ("ets", "delete_trap", 1) => bif!(erl_db::ets_delete_trap_1),
        ("ets", "select_trap", 1) => bif!(erl_db::ets_select_trap_1),
        ("ets", "count_trap", 1) => bif!(erl_db::ets_count_trap_1),
        ("ets", "reverse", 3) => bif!(erl_db::ets_reverse_3),
        ("erlang", "length", 3) => bif!(erl_bif_guard::erlang_length_trap),
        ("erts_internal", "term_to_binary_trap", 1) => bif!(external::term_to_binary_trap_1),
        ("erts_internal", "binary_to_term_trap", 1) => bif!(external::binary_to_term_trap_1),
        ("erts_internal", "binary_to_list_continue", 1) => {
            bif!(binary::binary_to_list_continue_1)
        }
        ("erlang", "binary_find_trap", 3) => bif!(erl_bif_binary::binary_find_trap),
        ("erlang", "binary_copy_trap", 3) => bif!(erl_bif_binary::binary_copy_trap),
        ("erlang", "binary_longest_prefix_trap", 4) => {
            bif!(erl_bif_binary::binary_longest_prefix_trap)
        }
        ("erlang", "binary_longest_suffix_trap", 4) => {
            bif!(erl_bif_binary::binary_longest_suffix_trap)
        }
        ("erlang", "characters_to_utf8_trap", 4) => bif!(erl_unicode::characters_to_utf8_trap),
        ("erlang", "characters_to_list_trap_1", 3) => bif!(erl_unicode::characters_to_list_trap_1),
        ("erlang", "characters_to_list_trap_2", 3) => bif!(erl_unicode::characters_to_list_trap_2),
        ("erlang", "characters_to_list_trap_3", 3) => bif!(erl_unicode::characters_to_list_trap_3),
        ("erlang", "characters_to_list_trap_4", 1) => bif!(erl_unicode::characters_to_list_trap_4),
        ("erts_internal", "iolist_size_continue", 1) => bif!(erl_iolist::iolist_size_continue_1),
        ("erts_internal", "list_to_bitstring_continue", 1) => {
            bif!(erl_iolist::list_to_bitstring_continue_1)
        }
        ("erts_internal", "iolist_to_iovec_continue", 1) => {
            bif!(erl_iolist::iolist_to_iovec_continue_1)
        }
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::special;
    use crate::natives::external;

    #[test]
    fn return_and_signal_continuations_are_hidden_trap_functions() {
        for function in ["bif_return_trap", "bif_handle_signals_return"] {
            similar_asserts::assert_eq!(special("erlang", function, 2), None);
            assert!(!super::has_function("erlang", function, 2));
            assert!(super::trap_function("erlang", function, 2).is_some());
        }
    }

    // install_bifs fills `bif_table[ep->bif_number]`; the export itself carries no function.
    #[test]
    fn a_bif_export_reaches_its_function_through_bif_number() {
        let atoms = arinsal_term::global_atoms();
        let mfa = (
            atoms.intern("erlang").expect("atom"),
            atoms.intern("self").expect("atom"),
            0,
        );
        let export = crate::export::active_export_entry(mfa).expect("install_bifs export");
        let number = export.bif_number();
        let spec = arinsal_spec::bif_lookup("erlang", "self", 0).expect("bif.tab entry");
        similar_asserts::assert_eq!(number, i32::from(spec.index));
        similar_asserts::assert_eq!(
            super::function(number),
            super::bif!(crate::natives::bif::self_0)
        );
        similar_asserts::assert_eq!(super::function(-1), 0);
    }

    #[test]
    fn monitor_bifs_are_installed_on_their_export_entries() {
        let entries: [(&str, u8, usize); 4] = [
            ("monitor", 2, bif!(crate::natives::bif::monitor_2)),
            ("monitor", 3, bif!(crate::natives::bif::monitor_3)),
            ("demonitor", 1, bif!(crate::natives::bif::demonitor_1)),
            ("demonitor", 2, bif!(crate::natives::bif::demonitor_2)),
        ];
        let atoms = arinsal_term::global_atoms();
        let erlang = atoms.intern("erlang").expect("module atom");
        for (function, arity, expected) in entries {
            let mfa = (
                erlang,
                atoms.intern(function).expect("function atom"),
                u32::from(arity),
            );
            let export = crate::export::export_entry_or_stub(mfa);
            let number = export.bif_number();
            similar_asserts::assert_eq!(
                super::function(number),
                expected,
                "erlang:{function}/{arity}"
            );
        }
    }

    #[test]
    fn external_term_bifs_have_direct_arity_one_entries() {
        let direct = [
            ("term_to_binary", bif!(external::term_to_binary_1)),
            ("external_size", bif!(external::external_size_1)),
            ("binary_to_term", bif!(external::binary_to_term_1)),
        ];
        for (function, expected) in direct {
            similar_asserts::assert_eq!(special("erlang", function, 1), Some(expected));
        }
        similar_asserts::assert_eq!(
            special("erlang", "term_to_binary", 2),
            Some(bif!(external::term_to_binary_2))
        );
        similar_asserts::assert_eq!(
            special("erlang", "binary_to_term", 2),
            Some(bif!(external::binary_to_term_2))
        );
    }

    #[test]
    fn record_re_and_coverage_bifs_have_direct_entries() {
        let records = [
            (
                "create",
                4,
                bif!(crate::natives::erl_record::records_create_4),
            ),
            (
                "update",
                4,
                bif!(crate::natives::erl_record::records_update_4),
            ),
            ("get", 2, bif!(crate::natives::erl_record::records_get_2)),
            (
                "get_module",
                1,
                bif!(crate::natives::erl_record::records_get_module_1),
            ),
            (
                "get_name",
                1,
                bif!(crate::natives::erl_record::records_get_name_1),
            ),
            (
                "get_field_names",
                1,
                bif!(crate::natives::erl_record::records_get_field_names_1),
            ),
            (
                "is_exported",
                1,
                bif!(crate::natives::erl_record::records_is_exported_1),
            ),
            (
                "get_definition",
                2,
                bif!(crate::natives::erl_record::records_get_definition_2),
            ),
        ];
        for (function, arity, expected) in records {
            similar_asserts::assert_eq!(special("records", function, arity), Some(expected));
            assert!(super::has_function("records", function, arity));
        }
        let re = [
            ("version", 0, bif!(crate::natives::erl_bif_re::re_version_0)),
            ("compile", 1, bif!(crate::natives::erl_bif_re::re_compile_1)),
            ("compile", 2, bif!(crate::natives::erl_bif_re::re_compile_2)),
            ("inspect", 2, bif!(crate::natives::erl_bif_re::re_inspect_2)),
            ("import", 1, bif!(crate::natives::erl_bif_re::re_import_1)),
        ];
        for (function, arity, expected) in re {
            similar_asserts::assert_eq!(special("re", function, arity), Some(expected));
            assert!(super::has_function("re", function, arity));
        }
        let coverage = [
            (
                "coverage_support",
                0,
                bif!(crate::natives::erl_bif_coverage::code_coverage_support_0),
            ),
            (
                "set_coverage_mode",
                1,
                bif!(crate::natives::erl_bif_coverage::code_set_coverage_mode_1),
            ),
            (
                "get_coverage_mode",
                0,
                bif!(crate::natives::erl_bif_coverage::code_get_coverage_mode_0),
            ),
            (
                "get_coverage_mode",
                1,
                bif!(crate::natives::erl_bif_coverage::code_get_coverage_mode_1),
            ),
            (
                "get_coverage",
                2,
                bif!(crate::natives::erl_bif_coverage::code_get_coverage_2),
            ),
            (
                "reset_coverage",
                1,
                bif!(crate::natives::erl_bif_coverage::code_reset_coverage_1),
            ),
        ];
        for (function, arity, expected) in coverage {
            similar_asserts::assert_eq!(special("code", function, arity), Some(expected));
            assert!(super::has_function("code", function, arity));
        }
    }

    #[test]
    fn debug_map_and_dist_ext_bifs_have_direct_entries() {
        let debug = [
            (
                "copy_shared",
                2,
                bif!(crate::natives::beam_debug::erts_debug_copy_shared_2),
            ),
            (
                "size_shared",
                1,
                bif!(crate::natives::beam_debug::erts_debug_size_shared_1),
            ),
            (
                "unaligned_bitstring",
                2,
                bif!(crate::natives::beam_debug::erts_debug_unaligned_bitstring_2),
            ),
            (
                "instructions",
                0,
                bif!(crate::natives::beam_debug::erts_debug_instructions_0),
            ),
            (
                "disassemble",
                1,
                bif!(crate::natives::beam_debug::erts_debug_disassemble_1),
            ),
            (
                "interpreter_size",
                0,
                bif!(crate::natives::beam_debug::erts_debug_interpreter_size_0),
            ),
            (
                "map_info",
                1,
                bif!(crate::natives::erl_map::erts_debug_map_info_1),
            ),
            (
                "dist_ext_to_term",
                2,
                bif!(crate::natives::external::erts_debug_dist_ext_to_term_2),
            ),
        ];
        for (function, arity, expected) in debug {
            similar_asserts::assert_eq!(special("erts_debug", function, arity), Some(expected));
            assert!(super::has_function("erts_debug", function, arity));
        }
        let internal = [
            (
                "map_to_tuple_keys",
                1,
                bif!(crate::natives::erl_map::erts_internal_map_to_tuple_keys_1),
            ),
            (
                "term_type",
                1,
                bif!(crate::natives::erl_map::erts_internal_term_type_1),
            ),
            (
                "map_hashmap_children",
                1,
                bif!(crate::natives::erl_map::erts_internal_map_hashmap_children_1),
            ),
            (
                "map_next",
                3,
                bif!(crate::natives::erl_map::erts_internal_map_next_3),
            ),
        ];
        for (function, arity, expected) in internal {
            similar_asserts::assert_eq!(special("erts_internal", function, arity), Some(expected));
            assert!(super::has_function("erts_internal", function, arity));
        }
        similar_asserts::assert_eq!(
            special("erlang", "process_info", 2),
            Some(bif!(crate::natives::erl_bif_info::process_info_2))
        );
        assert!(super::has_function("erlang", "process_info", 2));
        assert!(super::is_body(bif!(
            crate::natives::erl_bif_info::process_info_2
        )));
    }

    #[test]
    fn os_environment_bifs_have_direct_entries() {
        let entries = [
            ("env", 0, bif!(crate::natives::erl_bif_os::env_0)),
            ("getpid", 0, bif!(crate::natives::erl_bif_os::getpid_0)),
            ("getenv", 1, bif!(crate::natives::erl_bif_os::getenv_1)),
            ("putenv", 2, bif!(crate::natives::erl_bif_os::putenv_2)),
            ("unsetenv", 1, bif!(crate::natives::erl_bif_os::unsetenv_1)),
            (
                "set_signal",
                2,
                bif!(crate::natives::erl_bif_os::set_signal_2),
            ),
        ];
        for (function, arity, expected) in entries {
            similar_asserts::assert_eq!(special("os", function, arity), Some(expected));
            assert!(super::has_function("os", function, arity));
        }
    }

    #[test]
    fn process_info_1_module_info_and_lcnt_are_table_bodies() {
        use crate::natives::erl_bif_info;
        let entries = [
            (
                "erlang",
                "process_info",
                1,
                bif!(erl_bif_info::process_info_1),
            ),
            (
                "erlang",
                "get_module_info",
                1,
                bif!(erl_bif_info::get_module_info_1),
            ),
            (
                "erlang",
                "get_module_info",
                2,
                bif!(erl_bif_info::get_module_info_2),
            ),
            (
                "erts_internal",
                "is_process_alive",
                2,
                bif!(erl_bif_info::erts_internal_is_process_alive_2),
            ),
            (
                "erts_internal",
                "is_system_process",
                1,
                bif!(erl_bif_info::erts_internal_is_system_process_1),
            ),
            (
                "erts_internal",
                "process_display",
                2,
                bif!(erl_bif_info::erts_internal_process_display_2),
            ),
            (
                "erts_internal",
                "system_check",
                1,
                bif!(erl_bif_info::erts_internal_system_check_1),
            ),
            (
                "erts_debug",
                "lcnt_clear",
                0,
                // `dirty-cpu` in erl_dirty_bif.tab: the table entry is its erl_dirty_bif_wrap wrapper.
                bif!(
                    crate::natives::erl_dirty_bif_wrap::schedule_dirty_cpu_erts_debug_lcnt_clear_0
                ),
            ),
            (
                "error_logger",
                "warning_map",
                0,
                bif!(erl_bif_info::error_logger_warning_map_0),
            ),
            (
                "erts_debug",
                "get_internal_state",
                1,
                bif!(erl_bif_info::erts_debug_get_internal_state_1),
            ),
            (
                "erts_debug",
                "set_internal_state",
                2,
                bif!(erl_bif_info::erts_debug_set_internal_state_2),
            ),
        ];
        for (module, function, arity, expected) in entries {
            similar_asserts::assert_eq!(special(module, function, arity), Some(expected));
            assert!(super::is_body(expected));
            assert!(super::has_function(module, function, arity));
        }
    }

    #[test]
    fn former_process_bif_light_mfas_are_table_bodies() {
        use crate::natives::bif;
        let entries = [
            ("erlang", "dt_put_tag", 1, bif!(bif::dt_put_tag_1)),
            ("erlang", "dt_get_tag", 0, bif!(bif::dt_get_tag_0)),
            ("erlang", "dt_get_tag_data", 0, bif!(bif::dt_get_tag_data_0)),
            (
                "erlang",
                "dt_prepend_vm_tag_data",
                1,
                bif!(bif::dt_prepend_vm_tag_data_1),
            ),
            (
                "erlang",
                "dt_append_vm_tag_data",
                1,
                bif!(bif::dt_append_vm_tag_data_1),
            ),
            ("erlang", "dt_spread_tag", 1, bif!(bif::dt_spread_tag_1)),
            ("erlang", "dt_restore_tag", 1, bif!(bif::dt_restore_tag_1)),
            ("erlang", "nodes", 0, bif!(crate::natives::node::nodes_0)),
            ("erlang", "list_to_pid", 1, bif!(bif::list_to_pid_1)),
            (
                "erts_internal",
                "garbage_collect",
                1,
                bif!(bif::erts_internal_garbage_collect_1),
            ),
            (
                "erts_internal",
                "suspend_process",
                2,
                bif!(crate::natives::erl_process::erts_internal_suspend_process_2),
            ),
            (
                "os",
                "getpid",
                0,
                bif!(crate::natives::erl_bif_os::getpid_0),
            ),
        ];
        for (module, function, arity, expected) in entries {
            similar_asserts::assert_eq!(special(module, function, arity), Some(expected));
            assert!(super::is_body(expected));
            assert!(super::has_function(module, function, arity));
        }
    }

    #[test]
    fn ddll_exports_have_direct_bif_table_bodies() {
        for &(function, arity, expected) in &[
            (
                "try_load",
                3,
                bif!(crate::natives::erl_bif_ddll::try_load_3),
            ),
            (
                "try_unload",
                2,
                bif!(crate::natives::erl_bif_ddll::try_unload_2),
            ),
            (
                "loaded_drivers",
                0,
                bif!(crate::natives::erl_bif_ddll::loaded_drivers_0),
            ),
            ("info", 2, bif!(crate::natives::erl_bif_ddll::info_2)),
            ("monitor", 2, bif!(crate::natives::erl_bif_ddll::monitor_2)),
            (
                "demonitor",
                1,
                bif!(crate::natives::erl_bif_ddll::demonitor_1),
            ),
            (
                "format_error_int",
                1,
                bif!(crate::natives::erl_bif_ddll::format_error_int_1),
            ),
        ] {
            similar_asserts::assert_eq!(special("erl_ddll", function, arity), Some(expected));
            assert!(super::is_body(expected));
        }
    }

    #[test]
    fn boot_path_bifs_have_direct_table_bodies() {
        let entries = [
            (
                "erlang",
                "statistics",
                1,
                bif!(crate::natives::erl_bif_info::statistics_1),
            ),
            ("erlang", "halt", 2, bif!(crate::natives::node::halt_2)),
            (
                "erlang",
                "pid_to_list",
                1,
                bif!(crate::natives::bif::pid_to_list_1),
            ),
            (
                "erlang",
                "ref_to_list",
                1,
                bif!(crate::natives::bif::ref_to_list_1),
            ),
            (
                "erlang",
                "port_to_list",
                1,
                bif!(crate::natives::bif::port_to_list_1),
            ),
            (
                "erlang",
                "fun_to_list",
                1,
                bif!(crate::natives::bif::fun_to_list_1),
            ),
            (
                "erlang",
                "list_to_port",
                1,
                bif!(crate::natives::bif::list_to_port_1),
            ),
            (
                "erlang",
                "list_to_ref",
                1,
                bif!(crate::natives::bif::list_to_ref_1),
            ),
            (
                "erts_internal",
                "process_flag",
                3,
                bif!(crate::natives::bif::erts_internal_process_flag_3),
            ),
            (
                "erts_internal",
                "group_leader",
                3,
                bif!(crate::natives::bif::erts_internal_group_leader_3),
            ),
            (
                "erts_internal",
                "prepare_loading",
                2,
                bif!(crate::natives::code::erts_internal_prepare_loading_2),
            ),
            (
                "erlang",
                "finish_loading",
                1,
                bif!(crate::natives::code::finish_loading_1),
            ),
            (
                "erlang",
                "delete_module",
                1,
                bif!(crate::natives::code::delete_module_1),
            ),
            (
                "erts_internal",
                "purge_module",
                2,
                bif!(crate::natives::code::erts_internal_purge_module_2),
            ),
            (
                "erts_internal",
                "check_process_code",
                1,
                bif!(crate::natives::code::erts_internal_check_process_code_1),
            ),
            (
                "erts_internal",
                "check_dirty_process_code",
                2,
                bif!(crate::natives::code::erts_internal_check_dirty_process_code_2),
            ),
            (
                "erlang",
                "finish_after_on_load",
                2,
                bif!(crate::natives::code::finish_after_on_load_2),
            ),
            (
                "erts_internal",
                "beamfile_chunk",
                2,
                bif!(crate::natives::code::erts_internal_beamfile_chunk_2),
            ),
            (
                "erts_internal",
                "beamfile_module_md5",
                1,
                bif!(crate::natives::code::erts_internal_beamfile_module_md5_1),
            ),
            (
                "code",
                "get_debug_info",
                1,
                bif!(crate::natives::code::code_get_debug_info_1),
            ),
            (
                "erts_literal_area_collector",
                "send_copy_request",
                3,
                bif!(crate::natives::code::erts_literal_area_collector_send_copy_request_3),
            ),
            (
                "erts_literal_area_collector",
                "release_area_switch",
                0,
                bif!(crate::natives::code::erts_literal_area_collector_release_area_switch_0),
            ),
            (
                "persistent_term",
                "get",
                0,
                bif!(crate::natives::sys::persistent_term_get_0),
            ),
            (
                "erts_internal",
                "port_command",
                3,
                bif!(crate::natives::erl_bif_port::erts_internal_port_command_3),
            ),
        ];
        for (module, function, arity, expected) in entries {
            similar_asserts::assert_eq!(special(module, function, arity), Some(expected));
            assert!(super::is_body(expected));
            assert!(super::has_function(module, function, arity));
        }
        assert!(special("erlang", "call_on_load_function", 1).is_some());
    }

    #[test]
    fn string_list_to_float_has_a_direct_bif_table_body() {
        let expected = bif!(crate::natives::bif::string_list_to_float_1);
        similar_asserts::assert_eq!(special("string", "list_to_float", 1), Some(expected));
        assert!(super::is_body(expected));
    }

    #[test]
    fn nif_error_exports_have_direct_bif_table_bodies() {
        similar_asserts::assert_eq!(
            special("erlang", "nif_error", 1),
            Some(bif!(crate::natives::bif::nif_error_1))
        );
        similar_asserts::assert_eq!(
            special("erlang", "nif_error", 2),
            Some(bif!(crate::natives::bif::nif_error_2))
        );
    }

    #[test]
    fn dirty_process_handle_signals_has_a_direct_bif_table_body() {
        let expected = bif!(crate::natives::erl_proc_sig_queue::dirty_process_handle_signals_1);
        similar_asserts::assert_eq!(
            special("erts_internal", "dirty_process_handle_signals", 1),
            Some(expected)
        );
        assert!(super::is_body(expected));
    }

    #[test]
    fn trace_exports_have_direct_bif_table_bodies() {
        for &(function, arity, expected) in &[
            (
                "trace",
                3,
                bif!(crate::natives::erl_bif_trace::erts_internal_trace_3),
            ),
            (
                "trace",
                4,
                bif!(crate::natives::erl_bif_trace::erts_internal_trace_4),
            ),
            (
                "trace_pattern",
                3,
                bif!(crate::natives::erl_bif_trace::erts_internal_trace_pattern_3),
            ),
            (
                "trace_pattern",
                4,
                bif!(crate::natives::erl_bif_trace::erts_internal_trace_pattern_4),
            ),
        ] {
            similar_asserts::assert_eq!(special("erts_internal", function, arity), Some(expected));
            assert!(super::is_body(expected));
        }
    }

    #[test]
    fn info_tail_exports_have_direct_bif_table_bodies() {
        for &(module, function, arity, expected) in &[
            (
                "erlang",
                "statistics",
                1,
                bif!(crate::natives::erl_bif_info::statistics_1),
            ),
            (
                "erts_internal",
                "gather_alloc_histograms",
                1,
                bif!(crate::natives::erl_bif_info::erts_internal_gather_alloc_histograms_1),
            ),
            (
                "erts_internal",
                "gather_carrier_info",
                1,
                bif!(crate::natives::erl_bif_info::erts_internal_gather_carrier_info_1),
            ),
        ] {
            similar_asserts::assert_eq!(special(module, function, arity), Some(expected));
            assert!(super::is_body(expected));
        }
    }

    #[test]
    fn dist_control_data_exports_have_direct_bif_table_bodies() {
        similar_asserts::assert_eq!(
            special("erlang", "dist_ctrl_get_data", 1),
            Some(bif!(crate::natives::erl_bif_dist::dist_ctrl_get_data_1))
        );
        similar_asserts::assert_eq!(
            special("erlang", "dist_ctrl_put_data", 2),
            Some(bif!(crate::natives::erl_bif_dist::dist_ctrl_put_data_2))
        );
    }
}
