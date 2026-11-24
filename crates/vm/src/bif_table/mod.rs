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
        .and_then(|function| *function)
        .map_or(0, |function| function as usize)
}

/// Whether `bif_table[]` has a body of its own for this BIF.
// Port of erts/emulator/beam/erl_bif_table.c (`bif_table[].f`), OTP-29.1.1.
pub fn has_function(module: &str, function: &str, arity: u8) -> bool {
    arinsal_spec::bif_lookup(module, function, arity)
        .is_some_and(|bif| BIF_TABLE[usize::from(bif.index)].is_some())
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

/// Whether erts installed a BIF body at `f`.
#[cfg(any(target_arch = "aarch64", test))]
pub(crate) fn is_body(f: usize) -> bool {
    f != 0
}

use crate::natives::{
    beam_debug, bif_phash2, binary, erl_arith, erl_bif_atomics, erl_bif_binary, erl_bif_chksum,
    erl_bif_coverage, erl_bif_ddll, erl_bif_guard, erl_bif_info, erl_bif_lists, erl_bif_op,
    erl_bif_re, erl_bif_unique, erl_db, erl_hl_timer, erl_iolist, erl_map, erl_math,
    erl_proc_sig_queue, erl_process_dict, erl_ptab, erl_record, erl_time_sup, erl_unicode,
    external, register,
};

/// `bif_table[bif_number].f`, generated from OTP's `bif.tab` declarations.
// Port of erts/emulator/beam/erl_bif_table.c (`bif_table[]`), OTP-29.1.1.
#[allow(long_running_const_eval)]
static BIF_TABLE: [Option<Bif>; BIF_SIZE] = {
    let mut table: [Option<Bif>; BIF_SIZE] = [None; BIF_SIZE];
    table[bif_index("erts_debug", "breakpoint", 2)] =
        Some(crate::natives::erl_debugger::erts_debug_breakpoint_2);
    table[bif_index("erl_debugger", "supported", 0)] =
        Some(crate::natives::erl_debugger::erl_debugger_supported_0);
    table[bif_index("erl_debugger", "instrumentations", 0)] =
        Some(crate::natives::erl_debugger::erl_debugger_instrumentations_0);
    table[bif_index("erl_debugger", "toggle_instrumentations", 1)] =
        Some(crate::natives::erl_debugger::erl_debugger_toggle_instrumentations_1);
    table[bif_index("erl_debugger", "register", 1)] =
        Some(crate::natives::erl_debugger::erl_debugger_register_1);
    table[bif_index("erl_debugger", "unregister", 2)] =
        Some(crate::natives::erl_debugger::erl_debugger_unregister_2);
    table[bif_index("erl_debugger", "whereis", 0)] =
        Some(crate::natives::erl_debugger::erl_debugger_whereis_0);
    table[bif_index("erl_debugger", "breakpoint", 3)] =
        Some(crate::natives::erl_debugger::erl_debugger_breakpoint_3);
    table[bif_index("erl_debugger", "breakpoints", 1)] =
        Some(crate::natives::erl_debugger::erl_debugger_breakpoints_1);
    table[bif_index("erl_debugger", "breakpoints", 3)] =
        Some(crate::natives::erl_debugger::erl_debugger_breakpoints_3);
    table[bif_index("erl_debugger", "stack_frames", 2)] =
        Some(crate::natives::erl_debugger::erl_debugger_stack_frames_2);
    table[bif_index("erl_debugger", "peek_stack_frame_slot", 4)] =
        Some(crate::natives::erl_debugger::erl_debugger_peek_stack_frame_slot_4);
    table[bif_index("erl_debugger", "xregs_count", 1)] =
        Some(crate::natives::erl_debugger::erl_debugger_xregs_count_1);
    table[bif_index("erl_debugger", "peek_xreg", 3)] =
        Some(crate::natives::erl_debugger::erl_debugger_peek_xreg_3);
    table[bif_index("erts_internal", "notify_breakpoint_hit", 3)] =
        Some(crate::natives::erl_debugger::erts_internal_notify_breakpoint_hit_3);
    table[bif_index("re", "run", 2)] = Some(erl_bif_re::re_run_2);
    table[bif_index("re", "run", 3)] = Some(erl_bif_re::re_run_3);
    table[bif_index("re", "internal_run", 4)] = Some(erl_bif_re::re_internal_run_4);
    table[bif_index("re", "version", 0)] = Some(erl_bif_re::re_version_0);
    table[bif_index("re", "compile", 1)] = Some(erl_bif_re::re_compile_1);
    table[bif_index("re", "compile", 2)] = Some(erl_bif_re::re_compile_2);
    table[bif_index("re", "inspect", 2)] = Some(erl_bif_re::re_inspect_2);
    table[bif_index("re", "import", 1)] = Some(erl_bif_re::re_import_1);
    table[bif_index("records", "create", 4)] = Some(erl_record::records_create_4);
    table[bif_index("records", "update", 4)] = Some(erl_record::records_update_4);
    table[bif_index("records", "get", 2)] = Some(erl_record::records_get_2);
    table[bif_index("records", "get_module", 1)] = Some(erl_record::records_get_module_1);
    table[bif_index("records", "get_name", 1)] = Some(erl_record::records_get_name_1);
    table[bif_index("records", "get_field_names", 1)] = Some(erl_record::records_get_field_names_1);
    table[bif_index("records", "is_exported", 1)] = Some(erl_record::records_is_exported_1);
    table[bif_index("records", "get_definition", 2)] = Some(erl_record::records_get_definition_2);
    table[bif_index("code", "coverage_support", 0)] =
        Some(erl_bif_coverage::code_coverage_support_0);
    table[bif_index("code", "set_coverage_mode", 1)] =
        Some(erl_bif_coverage::code_set_coverage_mode_1);
    table[bif_index("code", "get_coverage_mode", 0)] =
        Some(erl_bif_coverage::code_get_coverage_mode_0);
    table[bif_index("code", "get_coverage_mode", 1)] =
        Some(erl_bif_coverage::code_get_coverage_mode_1);
    table[bif_index("code", "get_coverage", 2)] = Some(erl_bif_coverage::code_get_coverage_2);
    table[bif_index("code", "reset_coverage", 1)] = Some(erl_bif_coverage::code_reset_coverage_1);
    table[bif_index("erlang", "processes", 0)] = Some(erl_ptab::processes_0);
    table[bif_index("erlang", "ports", 0)] = Some(erl_ptab::ports_0);
    table[bif_index("erlang", "register", 2)] = Some(register::register_2);
    table[bif_index("erlang", "unregister", 1)] = Some(register::unregister_1);
    table[bif_index("erlang", "whereis", 1)] = Some(register::whereis_1);
    table[bif_index("erlang", "registered", 0)] = Some(register::registered_0);
    table[bif_index("erlang", "statistics", 1)] = Some(erl_bif_info::statistics_1);
    table[bif_index("erts_internal", "gather_alloc_histograms", 1)] =
        Some(erl_bif_info::erts_internal_gather_alloc_histograms_1);
    table[bif_index("erts_internal", "gather_carrier_info", 1)] =
        Some(erl_bif_info::erts_internal_gather_carrier_info_1);
    table[bif_index("erlang", "is_process_alive", 1)] = Some(erl_bif_info::is_process_alive_1);
    table[bif_index("erlang", "system_info", 1)] = Some(erl_bif_info::system_info_1);
    table[bif_index("erlang", "fun_info", 2)] = Some(erl_bif_info::fun_info_2);
    table[bif_index("erlang", "fun_info_mfa", 1)] = Some(erl_bif_info::fun_info_mfa_1);
    table[bif_index("erlang", "process_info", 1)] = Some(erl_bif_info::process_info_1);
    table[bif_index("erlang", "get_module_info", 1)] = Some(erl_bif_info::get_module_info_1);
    table[bif_index("erlang", "get_module_info", 2)] = Some(erl_bif_info::get_module_info_2);
    table[bif_index("erts_internal", "is_process_alive", 2)] =
        Some(erl_bif_info::erts_internal_is_process_alive_2);
    table[bif_index("erts_internal", "is_system_process", 1)] =
        Some(erl_bif_info::erts_internal_is_system_process_1);
    table[bif_index("erts_internal", "process_display", 2)] =
        Some(erl_bif_info::erts_internal_process_display_2);
    table[bif_index("erts_internal", "system_check", 1)] =
        Some(erl_bif_info::erts_internal_system_check_1);
    table[bif_index("erts_debug", "lcnt_clear", 0)] =
        Some(crate::natives::erl_dirty_bif_wrap::schedule_dirty_cpu_erts_debug_lcnt_clear_0);
    table[bif_index("erts_debug", "lcnt_collect", 0)] =
        Some(crate::natives::erl_dirty_bif_wrap::schedule_dirty_cpu_erts_debug_lcnt_collect_0);
    table[bif_index("erts_debug", "lcnt_control", 1)] =
        Some(erl_bif_info::erts_debug_lcnt_control_1);
    table[bif_index("erts_debug", "lcnt_control", 2)] =
        Some(crate::natives::erl_dirty_bif_wrap::schedule_dirty_cpu_erts_debug_lcnt_control_2);
    table[bif_index("error_logger", "warning_map", 0)] =
        Some(erl_bif_info::error_logger_warning_map_0);
    table[bif_index("erts_debug", "get_internal_state", 1)] =
        Some(erl_bif_info::erts_debug_get_internal_state_1);
    table[bif_index("erts_debug", "set_internal_state", 2)] =
        Some(erl_bif_info::erts_debug_set_internal_state_2);
    table[bif_index("erlang", "make_fun", 3)] = Some(crate::natives::bif::make_fun_3);
    table[bif_index("erlang", "bump_reductions", 1)] = Some(crate::natives::bif::bump_reductions_1);
    table[bif_index("erlang", "process_info", 2)] = Some(erl_bif_info::process_info_2);
    table[bif_index("erlang", "term_to_binary", 1)] = Some(external::term_to_binary_1);
    table[bif_index("erlang", "term_to_binary", 2)] = Some(external::term_to_binary_2);
    table[bif_index("erlang", "term_to_iovec", 1)] = Some(external::term_to_iovec_1);
    table[bif_index("erlang", "term_to_iovec", 2)] = Some(external::term_to_iovec_2);
    table[bif_index("erlang", "external_size", 1)] = Some(external::external_size_1);
    table[bif_index("erlang", "external_size", 2)] = Some(external::external_size_2);
    table[bif_index("erlang", "binary_to_term", 1)] = Some(external::binary_to_term_1);
    table[bif_index("erlang", "binary_to_term", 2)] = Some(external::binary_to_term_2);
    table[bif_index("erts_debug", "dist_ext_to_term", 2)] =
        Some(external::erts_debug_dist_ext_to_term_2);
    table[bif_index("erlang", "++", 2)] = Some(erl_bif_lists::ebif_plusplus_2);
    table[bif_index("erlang", "append", 2)] = Some(erl_bif_lists::append_2);
    table[bif_index("erlang", "--", 2)] = Some(erl_bif_lists::ebif_minusminus_2);
    table[bif_index("erlang", "subtract", 2)] = Some(erl_bif_lists::subtract_2);
    table[bif_index("lists", "member", 2)] = Some(erl_bif_lists::lists_member_2);
    table[bif_index("lists", "reverse", 2)] = Some(erl_bif_lists::lists_reverse_2);
    table[bif_index("lists", "keymember", 3)] = Some(erl_bif_lists::lists_keymember_3);
    table[bif_index("lists", "keysearch", 3)] = Some(erl_bif_lists::lists_keysearch_3);
    table[bif_index("lists", "keyfind", 3)] = Some(erl_bif_lists::lists_keyfind_3);
    table[bif_index("math", "cos", 1)] = Some(erl_math::cos_1);
    table[bif_index("math", "cosh", 1)] = Some(erl_math::cosh_1);
    table[bif_index("math", "sin", 1)] = Some(erl_math::sin_1);
    table[bif_index("math", "sinh", 1)] = Some(erl_math::sinh_1);
    table[bif_index("math", "tan", 1)] = Some(erl_math::tan_1);
    table[bif_index("math", "tanh", 1)] = Some(erl_math::tanh_1);
    table[bif_index("math", "acos", 1)] = Some(erl_math::acos_1);
    table[bif_index("math", "acosh", 1)] = Some(erl_math::acosh_1);
    table[bif_index("math", "asin", 1)] = Some(erl_math::asin_1);
    table[bif_index("math", "asinh", 1)] = Some(erl_math::asinh_1);
    table[bif_index("math", "atan", 1)] = Some(erl_math::atan_1);
    table[bif_index("math", "atanh", 1)] = Some(erl_math::atanh_1);
    table[bif_index("math", "erf", 1)] = Some(erl_math::erf_1);
    table[bif_index("math", "erfc", 1)] = Some(erl_math::erfc_1);
    table[bif_index("math", "exp", 1)] = Some(erl_math::exp_1);
    table[bif_index("math", "log", 1)] = Some(erl_math::log_1);
    table[bif_index("math", "log2", 1)] = Some(erl_math::log2_1);
    table[bif_index("math", "log10", 1)] = Some(erl_math::log10_1);
    table[bif_index("math", "pow", 2)] = Some(erl_math::pow_2);
    table[bif_index("math", "sqrt", 1)] = Some(erl_math::sqrt_1);
    table[bif_index("math", "ceil", 1)] = Some(erl_math::ceil_1);
    table[bif_index("math", "floor", 1)] = Some(erl_math::floor_1);
    table[bif_index("math", "fmod", 2)] = Some(erl_math::fmod_2);
    table[bif_index("math", "atan2", 2)] = Some(erl_math::atan2_2);
    table[bif_index("erlang", "crc32", 1)] = Some(erl_bif_chksum::crc32_1);
    table[bif_index("erlang", "crc32", 2)] = Some(erl_bif_chksum::crc32_2);
    table[bif_index("erlang", "crc32_combine", 3)] = Some(erl_bif_chksum::crc32_combine_3);
    table[bif_index("erlang", "adler32", 1)] = Some(erl_bif_chksum::adler32_1);
    table[bif_index("erlang", "adler32", 2)] = Some(erl_bif_chksum::adler32_2);
    table[bif_index("erlang", "adler32_combine", 3)] = Some(erl_bif_chksum::adler32_combine_3);
    table[bif_index("erlang", "md5", 1)] = Some(erl_bif_chksum::md5_1);
    table[bif_index("erlang", "md5_init", 0)] = Some(erl_bif_chksum::md5_init_0);
    table[bif_index("erlang", "md5_update", 2)] = Some(erl_bif_chksum::md5_update_2);
    table[bif_index("erlang", "md5_final", 1)] = Some(erl_bif_chksum::md5_final_1);
    table[bif_index("erlang", "make_ref", 0)] = Some(erl_bif_unique::make_ref_0);
    table[bif_index("erlang", "unique_integer", 0)] = Some(erl_bif_unique::unique_integer_0);
    table[bif_index("erlang", "unique_integer", 1)] = Some(erl_bif_unique::unique_integer_1);
    table[bif_index("erlang", "monotonic_time", 0)] = Some(erl_time_sup::monotonic_time_0);
    table[bif_index("erlang", "monotonic_time", 1)] = Some(erl_time_sup::monotonic_time_1);
    table[bif_index("erlang", "system_time", 0)] = Some(erl_time_sup::system_time_0);
    table[bif_index("erlang", "system_time", 1)] = Some(erl_time_sup::system_time_1);
    table[bif_index("os", "system_time", 0)] = Some(erl_time_sup::os_system_time_0);
    table[bif_index("os", "system_time", 1)] = Some(erl_time_sup::os_system_time_1);
    table[bif_index("os", "perf_counter", 0)] = Some(erl_time_sup::os_perf_counter_0);
    table[bif_index("erlang", "time_offset", 0)] = Some(erl_time_sup::time_offset_0);
    table[bif_index("erlang", "time_offset", 1)] = Some(erl_time_sup::time_offset_1);
    table[bif_index("erlang", "timestamp", 0)] = Some(erl_time_sup::timestamp_0);
    table[bif_index("os", "timestamp", 0)] = Some(erl_time_sup::os_timestamp_0);
    table[bif_index("erlang", "now", 0)] = Some(erl_time_sup::now_0);
    table[bif_index("erlang", "time", 0)] = Some(erl_time_sup::time_0);
    table[bif_index("erlang", "date", 0)] = Some(erl_time_sup::date_0);
    table[bif_index("erlang", "localtime", 0)] = Some(erl_time_sup::localtime_0);
    table[bif_index("erlang", "universaltime", 0)] = Some(erl_time_sup::universaltime_0);
    table[bif_index("erlang", "localtime_to_universaltime", 2)] =
        Some(erl_time_sup::localtime_to_universaltime_2);
    table[bif_index("erlang", "universaltime_to_localtime", 1)] =
        Some(erl_time_sup::universaltime_to_localtime_1);
    table[bif_index("erlang", "universaltime_to_posixtime", 1)] =
        Some(erl_time_sup::universaltime_to_posixtime_1);
    table[bif_index("erlang", "posixtime_to_universaltime", 1)] =
        Some(erl_time_sup::posixtime_to_universaltime_1);
    table[bif_index("erts_internal", "time_unit", 0)] = Some(erl_time_sup::time_unit_0);
    table[bif_index("erts_internal", "perf_counter_unit", 0)] =
        Some(erl_time_sup::perf_counter_unit_0);
    table[bif_index("ets", "insert", 2)] = Some(erl_db::ets_insert_2);
    table[bif_index("ets", "insert_new", 2)] = Some(erl_db::ets_insert_new_2);
    table[bif_index("ets", "lookup", 2)] = Some(erl_db::ets_lookup_2);
    table[bif_index("erlang", "match_spec_test", 3)] = Some(erl_db::match_spec_test_3);
    table[bif_index("erts_internal", "ets_lookup_binary_info", 2)] =
        Some(erl_db::ets_lookup_binary_info_2);
    table[bif_index("erts_internal", "ets_raw_first", 1)] = Some(erl_db::ets_raw_first_1);
    table[bif_index("erts_internal", "ets_raw_next", 2)] = Some(erl_db::ets_raw_next_2);
    table[bif_index("erts_internal", "ets_super_user", 1)] = Some(erl_db::ets_super_user_1);
    table[bif_index("ets", "new", 2)] = Some(erl_db::ets_new_2);
    table[bif_index("ets", "whereis", 1)] = Some(erl_db::ets_whereis_1);
    table[bif_index("ets", "rename", 2)] = Some(erl_db::ets_rename_2);
    table[bif_index("ets", "info", 1)] = Some(erl_db::ets_info_1);
    table[bif_index("ets", "info", 2)] = Some(erl_db::ets_info_2);
    table[bif_index("ets", "delete", 1)] = Some(erl_db::ets_delete_1);
    table[bif_index("ets", "delete", 2)] = Some(erl_db::ets_delete_2);
    table[bif_index("ets", "internal_delete_all", 2)] = Some(erl_db::ets_internal_delete_all_2);
    table[bif_index("ets", "setopts", 2)] = Some(erl_db::ets_setopts_2);
    table[bif_index("ets", "member", 2)] = Some(erl_db::ets_member_2);
    table[bif_index("ets", "take", 2)] = Some(erl_db::ets_take_2);
    table[bif_index("ets", "slot", 2)] = Some(erl_db::ets_slot_2);
    table[bif_index("ets", "first", 1)] = Some(erl_db::ets_first_1);
    table[bif_index("ets", "first_lookup", 1)] = Some(erl_db::ets_first_lookup_1);
    table[bif_index("ets", "last", 1)] = Some(erl_db::ets_last_1);
    table[bif_index("ets", "last_lookup", 1)] = Some(erl_db::ets_last_lookup_1);
    table[bif_index("ets", "next", 2)] = Some(erl_db::ets_next_2);
    table[bif_index("ets", "next_lookup", 2)] = Some(erl_db::ets_next_lookup_2);
    table[bif_index("ets", "prev", 2)] = Some(erl_db::ets_prev_2);
    table[bif_index("ets", "prev_lookup", 2)] = Some(erl_db::ets_prev_lookup_2);
    table[bif_index("ets", "safe_fixtable", 2)] = Some(erl_db::ets_safe_fixtable_2);
    table[bif_index("ets", "delete_object", 2)] = Some(erl_db::ets_delete_object_2);
    table[bif_index("ets", "give_away", 3)] = Some(erl_db::ets_give_away_3);
    table[bif_index("ets", "select", 1)] = Some(erl_db::ets_select_1);
    table[bif_index("ets", "select", 2)] = Some(erl_db::ets_select_2);
    table[bif_index("ets", "select", 3)] = Some(erl_db::ets_select_3);
    table[bif_index("ets", "select_reverse", 1)] = Some(erl_db::ets_select_reverse_1);
    table[bif_index("ets", "select_reverse", 2)] = Some(erl_db::ets_select_reverse_2);
    table[bif_index("ets", "select_reverse", 3)] = Some(erl_db::ets_select_reverse_3);
    table[bif_index("ets", "match", 1)] = Some(erl_db::ets_match_1);
    table[bif_index("ets", "match", 2)] = Some(erl_db::ets_match_2);
    table[bif_index("ets", "match", 3)] = Some(erl_db::ets_match_3);
    table[bif_index("ets", "match_object", 1)] = Some(erl_db::ets_match_object_1);
    table[bif_index("ets", "match_object", 2)] = Some(erl_db::ets_match_object_2);
    table[bif_index("ets", "match_object", 3)] = Some(erl_db::ets_match_object_3);
    table[bif_index("ets", "match_spec_compile", 1)] = Some(erl_db::ets_match_spec_compile_1);
    table[bif_index("ets", "is_compiled_ms", 1)] = Some(erl_db::ets_is_compiled_ms_1);
    table[bif_index("ets", "internal_request_all", 0)] = Some(erl_db::ets_internal_request_all_0);
    table[bif_index("ets", "match_spec_run_r", 3)] = Some(erl_db::ets_match_spec_run_r_3);
    table[bif_index("ets", "select_count", 2)] = Some(erl_db::ets_select_count_2);
    table[bif_index("ets", "internal_select_delete", 2)] =
        Some(erl_db::ets_internal_select_delete_2);
    table[bif_index("ets", "select_replace", 2)] = Some(erl_db::ets_select_replace_2);
    table[bif_index("ets", "lookup_element", 3)] = Some(erl_db::ets_lookup_element_3);
    table[bif_index("ets", "lookup_element", 4)] = Some(erl_db::ets_lookup_element_4);
    table[bif_index("ets", "update_element", 3)] = Some(erl_db::ets_update_element_3);
    table[bif_index("ets", "update_element", 4)] = Some(erl_db::ets_update_element_4);
    table[bif_index("ets", "update_counter", 3)] = Some(erl_db::ets_update_counter_3);
    table[bif_index("ets", "update_counter", 4)] = Some(erl_db::ets_update_counter_4);
    table[bif_index("erts_internal", "atomics_new", 2)] = Some(erl_bif_atomics::atomics_new_2);
    table[bif_index("atomics", "put", 3)] = Some(erl_bif_atomics::atomics_put_3);
    table[bif_index("atomics", "get", 2)] = Some(erl_bif_atomics::atomics_get_2);
    table[bif_index("atomics", "add", 3)] = Some(erl_bif_atomics::atomics_add_3);
    table[bif_index("atomics", "add_get", 3)] = Some(erl_bif_atomics::atomics_add_get_3);
    table[bif_index("atomics", "exchange", 3)] = Some(erl_bif_atomics::atomics_exchange_3);
    table[bif_index("atomics", "compare_exchange", 4)] =
        Some(erl_bif_atomics::atomics_compare_exchange_4);
    table[bif_index("atomics", "info", 1)] = Some(erl_bif_atomics::atomics_info_1);
    table[bif_index("erts_internal", "counters_new", 1)] = Some(erl_bif_atomics::counters_new_1);
    table[bif_index("erts_internal", "counters_get", 2)] = Some(erl_bif_atomics::counters_get_2);
    table[bif_index("erts_internal", "counters_add", 3)] = Some(erl_bif_atomics::counters_add_3);
    table[bif_index("erts_internal", "counters_put", 3)] = Some(erl_bif_atomics::counters_put_3);
    table[bif_index("erts_internal", "counters_info", 1)] = Some(erl_bif_atomics::counters_info_1);
    table[bif_index("erlang", "phash", 2)] = Some(crate::natives::bif::phash_2);
    table[bif_index("erlang", "phash2", 1)] = Some(bif_phash2::phash2_1);
    table[bif_index("erlang", "phash2", 2)] = Some(bif_phash2::phash2_2);
    table[bif_index("erlang", "atom_to_list", 1)] = Some(crate::natives::bif::atom_to_list_1);
    table[bif_index("erlang", "list_to_atom", 1)] = Some(crate::natives::bif::list_to_atom_1);
    table[bif_index("erlang", "list_to_existing_atom", 1)] =
        Some(crate::natives::bif::list_to_existing_atom_1);
    table[bif_index("erlang", "float_to_list", 1)] = Some(crate::natives::bif::float_to_list_1);
    table[bif_index("erlang", "float_to_list", 2)] = Some(crate::natives::bif::float_to_list_2);
    table[bif_index("erlang", "float_to_binary", 1)] = Some(crate::natives::bif::float_to_binary_1);
    table[bif_index("erlang", "float_to_binary", 2)] = Some(crate::natives::bif::float_to_binary_2);
    table[bif_index("erlang", "list_to_float", 1)] = Some(crate::natives::bif::list_to_float);
    table[bif_index("erlang", "binary_to_float", 1)] = Some(crate::natives::bif::binary_to_float);
    table[bif_index("erlang", "integer_to_binary", 1)] =
        Some(crate::natives::bif::integer_to_binary_1);
    table[bif_index("erlang", "integer_to_binary", 2)] =
        Some(crate::natives::bif::integer_to_binary_2);
    table[bif_index("erlang", "error", 2)] = Some(crate::natives::bif::error_2);
    table[bif_index("erlang", "error", 3)] = Some(crate::natives::bif::error_3);
    table[bif_index("erlang", "is_builtin", 3)] = Some(crate::natives::bif::is_builtin_3);
    table[bif_index("erts_internal", "cmp_term", 2)] = Some(crate::natives::bif::cmp_term_2);
    table[bif_index("erts_debug", "copy_shared", 2)] = Some(beam_debug::erts_debug_copy_shared_2);
    table[bif_index("erts_debug", "flat_size", 1)] = Some(crate::natives::erts_debug::flat_size_1);
    table[bif_index("erts_debug", "same", 2)] = Some(crate::natives::erts_debug::same_2);
    table[bif_index("erts_debug", "dirty", 3)] =
        Some(crate::natives::erts_debug::erts_debug_dirty_3);
    table[bif_index("erts_debug", "dirty_cpu", 2)] =
        Some(crate::natives::erl_dirty_bif_wrap::schedule_dirty_cpu_erts_debug_dirty_cpu_2);
    table[bif_index("erts_debug", "dirty_io", 2)] =
        Some(crate::natives::erl_dirty_bif_wrap::schedule_dirty_io_erts_debug_dirty_io_2);
    table[bif_index("erts_debug", "size_shared", 1)] = Some(beam_debug::erts_debug_size_shared_1);
    table[bif_index("erts_debug", "unaligned_bitstring", 2)] =
        Some(beam_debug::erts_debug_unaligned_bitstring_2);
    table[bif_index("erts_debug", "instructions", 0)] = Some(beam_debug::erts_debug_instructions_0);
    table[bif_index("erts_debug", "disassemble", 1)] = Some(beam_debug::erts_debug_disassemble_1);
    table[bif_index("erts_debug", "interpreter_size", 0)] =
        Some(beam_debug::erts_debug_interpreter_size_0);
    table[bif_index("unicode", "bin_is_7bit", 1)] =
        Some(crate::natives::erl_unicode_atom::bin_is_7bit_1);
    table[bif_index("erlang", "hd", 1)] = Some(crate::natives::bif::hd_1);
    table[bif_index("erlang", "tl", 1)] = Some(crate::natives::bif::tl_1);
    table[bif_index("erlang", "element", 2)] = Some(crate::natives::bif::element_2);
    table[bif_index("erlang", "setelement", 3)] = Some(crate::natives::bif::setelement_3);
    table[bif_index("erlang", "tuple_size", 1)] = Some(crate::natives::bif::tuple_size_1);
    table[bif_index("erlang", "error", 1)] = Some(crate::natives::bif::error_1);
    table[bif_index("erlang", "nif_error", 1)] = Some(crate::natives::bif::nif_error_1);
    table[bif_index("erlang", "nif_error", 2)] = Some(crate::natives::bif::nif_error_2);
    table[bif_index("erlang", "exit", 1)] = Some(crate::natives::bif::exit_1);
    table[bif_index("erlang", "throw", 1)] = Some(crate::natives::bif::throw_1);
    table[bif_index("erlang", "raise", 3)] = Some(crate::natives::bif::raise_3);
    table[bif_index("erlang", "tuple_to_list", 1)] = Some(crate::natives::bif::tuple_to_list_1);
    table[bif_index("erlang", "list_to_tuple", 1)] = Some(crate::natives::bif::list_to_tuple_1);
    table[bif_index("erlang", "make_tuple", 2)] = Some(crate::natives::bif::make_tuple_2);
    table[bif_index("erlang", "make_tuple", 3)] = Some(crate::natives::bif::make_tuple_3);
    table[bif_index("erlang", "append_element", 2)] = Some(crate::natives::bif::append_element_2);
    table[bif_index("erlang", "delete_element", 2)] = Some(crate::natives::bif::delete_element_2);
    table[bif_index("erlang", "insert_element", 3)] = Some(crate::natives::bif::insert_element_3);
    table[bif_index("maps", "put", 3)] = Some(erl_map::maps_put_3);
    table[bif_index("maps", "update", 3)] = Some(erl_map::maps_update_3);
    table[bif_index("maps", "remove", 2)] = Some(erl_map::maps_remove_2);
    table[bif_index("maps", "take", 2)] = Some(erl_map::maps_take_2);
    table[bif_index("erlang", "map_size", 1)] = Some(erl_map::map_size_1);
    table[bif_index("erlang", "map_get", 2)] = Some(erl_map::map_get_2);
    table[bif_index("erlang", "is_map_key", 2)] = Some(erl_map::is_map_key_2);
    table[bif_index("maps", "from_list", 1)] = Some(erl_map::maps_from_list_1);
    table[bif_index("maps", "from_keys", 2)] = Some(erl_map::maps_from_keys_2);
    table[bif_index("maps", "keys", 1)] = Some(erl_map::maps_keys_1);
    table[bif_index("maps", "values", 1)] = Some(erl_map::maps_values_1);
    table[bif_index("maps", "merge", 2)] = Some(erl_map::maps_merge_2);
    table[bif_index("maps", "find", 2)] = Some(erl_map::maps_find_2);
    table[bif_index("maps", "get", 2)] = Some(erl_map::maps_get_2);
    table[bif_index("maps", "is_key", 2)] = Some(erl_map::maps_is_key_2);
    table[bif_index("erts_debug", "map_info", 1)] = Some(erl_map::erts_debug_map_info_1);
    table[bif_index("erts_internal", "map_to_tuple_keys", 1)] =
        Some(erl_map::erts_internal_map_to_tuple_keys_1);
    table[bif_index("erts_internal", "term_type", 1)] = Some(erl_map::erts_internal_term_type_1);
    table[bif_index("erts_internal", "map_hashmap_children", 1)] =
        Some(erl_map::erts_internal_map_hashmap_children_1);
    table[bif_index("erts_internal", "map_next", 3)] = Some(erl_map::erts_internal_map_next_3);
    table[bif_index("erlang", "binary_to_list", 1)] = Some(binary::binary_to_list_1);
    table[bif_index("erlang", "binary_to_list", 3)] = Some(binary::binary_to_list_3);
    table[bif_index("erlang", "bitstring_to_list", 1)] = Some(binary::bitstring_to_list_1);
    table[bif_index("erlang", "split_binary", 2)] = Some(binary::split_binary_2);
    table[bif_index("binary", "compile_pattern", 1)] =
        Some(erl_bif_binary::binary_compile_pattern_1);
    table[bif_index("binary", "match", 2)] = Some(erl_bif_binary::binary_match_2);
    table[bif_index("binary", "match", 3)] = Some(erl_bif_binary::binary_match_3);
    table[bif_index("binary", "matches", 2)] = Some(erl_bif_binary::binary_matches_2);
    table[bif_index("binary", "matches", 3)] = Some(erl_bif_binary::binary_matches_3);
    table[bif_index("binary", "split", 2)] = Some(erl_bif_binary::binary_split_2);
    table[bif_index("binary", "split", 3)] = Some(erl_bif_binary::binary_split_3);
    table[bif_index("binary", "first", 1)] = Some(erl_bif_binary::binary_first_1);
    table[bif_index("binary", "last", 1)] = Some(erl_bif_binary::binary_last_1);
    table[bif_index("binary", "at", 2)] = Some(erl_bif_binary::binary_at_2);
    table[bif_index("binary", "referenced_byte_size", 1)] =
        Some(erl_bif_binary::binary_referenced_byte_size_1);
    table[bif_index("binary", "longest_common_prefix", 1)] =
        Some(erl_bif_binary::binary_longest_common_prefix_1);
    table[bif_index("binary", "longest_common_suffix", 1)] =
        Some(erl_bif_binary::binary_longest_common_suffix_1);
    table[bif_index("binary", "encode_unsigned", 1)] =
        Some(erl_bif_binary::binary_encode_unsigned_1);
    table[bif_index("binary", "encode_unsigned", 2)] =
        Some(erl_bif_binary::binary_encode_unsigned_2);
    table[bif_index("binary", "decode_unsigned", 1)] =
        Some(erl_bif_binary::binary_decode_unsigned_1);
    table[bif_index("binary", "decode_unsigned", 2)] =
        Some(erl_bif_binary::binary_decode_unsigned_2);
    table[bif_index("binary", "copy", 1)] = Some(erl_bif_binary::binary_copy_1);
    table[bif_index("binary", "copy", 2)] = Some(erl_bif_binary::binary_copy_2);
    table[bif_index("unicode", "characters_to_binary", 2)] =
        Some(erl_unicode::unicode_characters_to_binary_2);
    table[bif_index("unicode", "characters_to_list", 2)] =
        Some(erl_unicode::unicode_characters_to_list_2);
    table[bif_index("prim_file", "internal_name2native", 1)] =
        Some(erl_unicode::prim_file_internal_name2native_1);
    table[bif_index("prim_file", "internal_native2name", 1)] =
        Some(erl_unicode::prim_file_internal_native2name_1);
    table[bif_index("prim_file", "internal_normalize_utf8", 1)] =
        Some(erl_unicode::prim_file_internal_normalize_utf8_1);
    table[bif_index("prim_file", "is_translatable", 1)] =
        Some(erl_unicode::prim_file_is_translatable_1);
    table[bif_index("file", "native_name_encoding", 0)] =
        Some(erl_unicode::file_native_name_encoding_0);
    table[bif_index("io", "printable_range", 0)] = Some(erl_unicode::io_printable_range_0);
    table[bif_index("erlang", "iolist_size", 1)] = Some(erl_iolist::iolist_size_1);
    table[bif_index("erlang", "list_to_binary", 1)] = Some(erl_iolist::list_to_binary_1);
    table[bif_index("binary", "list_to_bin", 1)] = Some(erl_iolist::binary_list_to_bin_1);
    table[bif_index("erlang", "iolist_to_binary", 1)] = Some(erl_iolist::iolist_to_binary_1);
    table[bif_index("erlang", "list_to_bitstring", 1)] = Some(erl_iolist::list_to_bitstring_1);
    table[bif_index("erlang", "iolist_to_iovec", 1)] = Some(erl_iolist::iolist_to_iovec_1);
    table[bif_index("erlang", "size", 1)] = Some(erl_bif_guard::size_1);
    table[bif_index("erlang", "is_integer", 3)] = Some(erl_bif_guard::is_integer_3);
    table[bif_index("erlang", "length", 1)] = Some(erl_bif_guard::length_1);
    table[bif_index("erlang", "min", 2)] = Some(erl_bif_guard::min_2);
    table[bif_index("erlang", "max", 2)] = Some(erl_bif_guard::max_2);
    table[bif_index("erlang", "abs", 1)] = Some(erl_bif_guard::abs_1);
    table[bif_index("erlang", "float", 1)] = Some(erl_bif_guard::float_1);
    table[bif_index("erlang", "trunc", 1)] = Some(erl_bif_guard::trunc_1);
    table[bif_index("erlang", "round", 1)] = Some(erl_bif_guard::round_1);
    table[bif_index("erlang", "ceil", 1)] = Some(erl_bif_guard::ceil_1);
    table[bif_index("erlang", "floor", 1)] = Some(erl_bif_guard::floor_1);
    table[bif_index("erlang", "and", 2)] = Some(erl_bif_op::and_2);
    table[bif_index("erlang", "or", 2)] = Some(erl_bif_op::or_2);
    table[bif_index("erlang", "xor", 2)] = Some(erl_bif_op::xor_2);
    table[bif_index("erlang", "not", 1)] = Some(erl_bif_op::not_1);
    table[bif_index("erlang", ">", 2)] = Some(erl_bif_op::sgt_2);
    table[bif_index("erlang", ">=", 2)] = Some(erl_bif_op::sge_2);
    table[bif_index("erlang", "<", 2)] = Some(erl_bif_op::slt_2);
    table[bif_index("erlang", "=<", 2)] = Some(erl_bif_op::sle_2);
    table[bif_index("erlang", "=:=", 2)] = Some(erl_bif_op::seq_2);
    table[bif_index("erlang", "==", 2)] = Some(erl_bif_op::seqeq_2);
    table[bif_index("erlang", "=/=", 2)] = Some(erl_bif_op::sneq_2);
    table[bif_index("erlang", "/=", 2)] = Some(erl_bif_op::sneqeq_2);
    table[bif_index("erlang", "is_atom", 1)] = Some(erl_bif_op::is_atom_1);
    table[bif_index("erlang", "is_list", 1)] = Some(erl_bif_op::is_list_1);
    table[bif_index("erlang", "is_tuple", 1)] = Some(erl_bif_op::is_tuple_1);
    table[bif_index("erlang", "is_float", 1)] = Some(erl_bif_op::is_float_1);
    table[bif_index("erlang", "is_integer", 1)] = Some(erl_bif_op::is_integer_1);
    table[bif_index("erlang", "is_number", 1)] = Some(erl_bif_op::is_number_1);
    table[bif_index("erlang", "is_pid", 1)] = Some(erl_bif_op::is_pid_1);
    table[bif_index("erlang", "is_port", 1)] = Some(erl_bif_op::is_port_1);
    table[bif_index("erlang", "is_reference", 1)] = Some(erl_bif_op::is_reference_1);
    table[bif_index("erlang", "is_binary", 1)] = Some(erl_bif_op::is_binary_1);
    table[bif_index("erlang", "is_bitstring", 1)] = Some(erl_bif_op::is_bitstring_1);
    table[bif_index("erlang", "is_function", 1)] = Some(erl_bif_op::is_function_1);
    table[bif_index("erlang", "is_function", 2)] = Some(erl_bif_op::is_function_2);
    table[bif_index("erlang", "is_boolean", 1)] = Some(erl_bif_op::is_boolean_1);
    table[bif_index("erlang", "is_record", 1)] = Some(erl_bif_op::is_record_1);
    table[bif_index("erlang", "is_record", 2)] = Some(erl_bif_op::is_record_2);
    table[bif_index("erlang", "is_record", 3)] = Some(erl_bif_op::is_record_3);
    table[bif_index("erlang", "is_map", 1)] = Some(erl_bif_op::is_map_1);
    table[bif_index("erlang", "+", 1)] = Some(erl_arith::plus_1);
    table[bif_index("erlang", "+", 2)] = Some(erl_arith::add_2);
    table[bif_index("erlang", "-", 1)] = Some(erl_arith::neg_1);
    table[bif_index("erlang", "-", 2)] = Some(erl_arith::sub_2);
    table[bif_index("erlang", "*", 2)] = Some(erl_arith::mul_2);
    table[bif_index("erlang", "/", 2)] = Some(erl_arith::fdiv_2);
    table[bif_index("erlang", "div", 2)] = Some(erl_arith::int_div_2);
    table[bif_index("erlang", "rem", 2)] = Some(erl_arith::rem_2);
    table[bif_index("erlang", "band", 2)] = Some(erl_arith::band_2);
    table[bif_index("erlang", "bor", 2)] = Some(erl_arith::bor_2);
    table[bif_index("erlang", "bxor", 2)] = Some(erl_arith::bxor_2);
    table[bif_index("erlang", "bsl", 2)] = Some(erl_arith::bsl_2);
    table[bif_index("erlang", "bsr", 2)] = Some(erl_arith::bsr_2);
    table[bif_index("erlang", "bnot", 1)] = Some(erl_arith::bnot_1);
    table[bif_index("erlang", "integer_to_list", 1)] = Some(erl_arith::integer_to_list_1);
    table[bif_index("erlang", "integer_to_list", 2)] = Some(erl_arith::integer_to_list_2);
    table[bif_index("erts_internal", "list_to_integer", 2)] = Some(erl_arith::list_to_integer_2);
    table[bif_index("erts_internal", "binary_to_integer", 2)] =
        Some(erl_arith::binary_to_integer_2);
    table[bif_index("string", "list_to_float", 1)] =
        Some(crate::natives::bif::string_list_to_float_1);
    table[bif_index("erts_internal", "dirty_process_handle_signals", 1)] =
        Some(erl_proc_sig_queue::dirty_process_handle_signals_1);
    table[bif_index("erl_ddll", "try_load", 3)] = Some(erl_bif_ddll::try_load_3);
    table[bif_index("erl_ddll", "try_unload", 2)] = Some(erl_bif_ddll::try_unload_2);
    table[bif_index("erl_ddll", "loaded_drivers", 0)] = Some(erl_bif_ddll::loaded_drivers_0);
    table[bif_index("erl_ddll", "info", 2)] = Some(erl_bif_ddll::info_2);
    table[bif_index("erl_ddll", "monitor", 2)] = Some(erl_bif_ddll::monitor_2);
    table[bif_index("erl_ddll", "demonitor", 1)] = Some(erl_bif_ddll::demonitor_1);
    table[bif_index("erl_ddll", "format_error_int", 1)] = Some(erl_bif_ddll::format_error_int_1);
    table[bif_index("erlang", "get", 0)] = Some(erl_process_dict::get_0);
    table[bif_index("erlang", "get", 1)] = Some(erl_process_dict::get_1);
    table[bif_index("erlang", "get_keys", 0)] = Some(erl_process_dict::get_keys_0);
    table[bif_index("erlang", "get_keys", 1)] = Some(erl_process_dict::get_keys_1);
    table[bif_index("erlang", "put", 2)] = Some(erl_process_dict::put_2);
    table[bif_index("erlang", "erase", 0)] = Some(erl_process_dict::erase_0);
    table[bif_index("erlang", "erase", 1)] = Some(erl_process_dict::erase_1);
    table[bif_index("os", "env", 0)] = Some(crate::natives::erl_bif_os::env_0);
    table[bif_index("os", "getpid", 0)] = Some(crate::natives::erl_bif_os::getpid_0);
    table[bif_index("os", "getenv", 1)] = Some(crate::natives::erl_bif_os::getenv_1);
    table[bif_index("os", "putenv", 2)] = Some(crate::natives::erl_bif_os::putenv_2);
    table[bif_index("os", "unsetenv", 1)] = Some(crate::natives::erl_bif_os::unsetenv_1);
    table[bif_index("os", "set_signal", 2)] = Some(crate::natives::erl_bif_os::set_signal_2);
    table[bif_index("erlang", "atom_to_binary", 2)] =
        Some(crate::natives::erl_unicode_atom::atom_to_binary_2);
    table[bif_index("erlang", "binary_to_atom", 2)] =
        Some(crate::natives::erl_unicode_atom::binary_to_atom_2);
    table[bif_index("erlang", "binary_to_existing_atom", 2)] =
        Some(crate::natives::erl_unicode_atom::binary_to_existing_atom_2);
    table[bif_index("erlang", "byte_size", 1)] = Some(erl_bif_guard::byte_size_1);
    table[bif_index("erlang", "bit_size", 1)] = Some(erl_bif_guard::bit_size_1);
    table[bif_index("erlang", "binary_part", 2)] = Some(erl_bif_binary::binary_part_2);
    table[bif_index("erlang", "binary_part", 3)] = Some(erl_bif_binary::binary_part_3);
    table[bif_index("binary", "part", 2)] = Some(erl_bif_binary::binary_part_2);
    table[bif_index("binary", "part", 3)] = Some(erl_bif_binary::binary_part_3);
    table[bif_index("erlang", "node", 0)] = Some(crate::dist::node_0);
    table[bif_index("erlang", "node", 1)] = Some(crate::dist::node_1);
    table[bif_index("persistent_term", "get", 0)] =
        Some(crate::natives::sys::persistent_term_get_0);
    table[bif_index("persistent_term", "get", 1)] =
        Some(crate::natives::sys::persistent_term_get_1);
    table[bif_index("persistent_term", "get", 2)] =
        Some(crate::natives::sys::persistent_term_get_2);
    table[bif_index("persistent_term", "put", 2)] =
        Some(crate::natives::sys::persistent_term_put_2);
    table[bif_index("persistent_term", "put_new", 2)] =
        Some(crate::natives::sys::persistent_term_put_new_2);
    table[bif_index("persistent_term", "erase", 1)] =
        Some(crate::natives::sys::persistent_term_erase_1);
    table[bif_index("persistent_term", "info", 0)] =
        Some(crate::natives::sys::persistent_term_info_0);
    table[bif_index("erts_internal", "erase_persistent_terms", 0)] =
        Some(crate::natives::sys::erase_persistent_terms_0);
    table[bif_index("erlang", "hibernate", 3)] = Some(crate::natives::bif::hibernate_3);
    table[bif_index("erlang", "monitor", 2)] = Some(crate::natives::bif::monitor_2);
    table[bif_index("erlang", "monitor", 3)] = Some(crate::natives::bif::monitor_3);
    table[bif_index("erlang", "demonitor", 1)] = Some(crate::natives::bif::demonitor_1);
    table[bif_index("erlang", "demonitor", 2)] = Some(crate::natives::bif::demonitor_2);
    table[bif_index("erlang", "self", 0)] = Some(crate::natives::bif::self_0);
    table[bif_index("erlang", "group_leader", 0)] = Some(crate::natives::bif::group_leader_0);
    table[bif_index("erts_internal", "group_leader", 2)] =
        Some(crate::natives::bif::erts_internal_group_leader_2);
    table[bif_index("erlang", "process_flag", 2)] = Some(crate::natives::bif::process_flag_2);
    table[bif_index("erts_internal", "process_flag", 3)] =
        Some(crate::natives::bif::erts_internal_process_flag_3);
    table[bif_index("erts_internal", "group_leader", 3)] =
        Some(crate::natives::bif::erts_internal_group_leader_3);
    table[bif_index("erlang", "pid_to_list", 1)] = Some(crate::natives::bif::pid_to_list_1);
    table[bif_index("erlang", "ref_to_list", 1)] = Some(crate::natives::bif::ref_to_list_1);
    table[bif_index("erlang", "port_to_list", 1)] = Some(crate::natives::bif::port_to_list_1);
    table[bif_index("erlang", "fun_to_list", 1)] = Some(crate::natives::bif::fun_to_list_1);
    table[bif_index("erlang", "list_to_port", 1)] = Some(crate::natives::bif::list_to_port_1);
    table[bif_index("erlang", "list_to_ref", 1)] = Some(crate::natives::bif::list_to_ref_1);
    table[bif_index("erlang", "!", 2)] = Some(crate::natives::bif::ebif_bang_2);
    table[bif_index("erlang", "send", 2)] = Some(crate::natives::bif::send_2);
    table[bif_index("erlang", "send", 3)] = Some(crate::natives::bif::send_3);
    table[bif_index("erlang", "link", 1)] = Some(crate::natives::bif::link_1);
    table[bif_index("erlang", "link", 2)] = Some(crate::natives::bif::link_2);
    table[bif_index("erlang", "unlink", 1)] = Some(crate::natives::bif::unlink_1);
    table[bif_index("erlang", "exit", 2)] = Some(crate::natives::bif::exit_2);
    table[bif_index("erlang", "exit", 3)] = Some(crate::natives::bif::exit_3);
    table[bif_index("erlang", "exit_signal", 2)] = Some(crate::natives::bif::exit_signal_2);
    table[bif_index("erlang", "exit_signal", 3)] = Some(crate::natives::bif::exit_signal_3);
    table[bif_index("erlang", "spawn", 3)] = Some(crate::natives::bif::spawn_3);
    table[bif_index("erlang", "loaded", 0)] = Some(crate::natives::beam_bif_load::loaded_0);
    table[bif_index("erlang", "pre_loaded", 0)] = Some(crate::natives::beam_bif_load::pre_loaded_0);
    table[bif_index("erlang", "module_loaded", 1)] =
        Some(crate::natives::beam_bif_load::module_loaded_1);
    table[bif_index("erlang", "check_old_code", 1)] =
        Some(crate::natives::beam_bif_load::check_old_code_1);
    table[bif_index("erlang", "call_on_load_function", 1)] =
        Some(crate::natives::beam_bif_load::call_on_load_function_1);
    table[bif_index("erlang", "function_exported", 3)] =
        Some(crate::natives::bif::function_exported_3);
    table[bif_index("erlang", "list_to_pid", 1)] = Some(crate::natives::bif::list_to_pid_1);
    table[bif_index("erts_internal", "garbage_collect", 1)] =
        Some(crate::natives::bif::erts_internal_garbage_collect_1);
    table[bif_index("erlang", "dt_put_tag", 1)] = Some(crate::natives::bif::dt_put_tag_1);
    table[bif_index("erlang", "dt_get_tag", 0)] = Some(crate::natives::bif::dt_get_tag_0);
    table[bif_index("erlang", "dt_get_tag_data", 0)] = Some(crate::natives::bif::dt_get_tag_data_0);
    table[bif_index("erlang", "dt_prepend_vm_tag_data", 1)] =
        Some(crate::natives::bif::dt_prepend_vm_tag_data_1);
    table[bif_index("erlang", "dt_append_vm_tag_data", 1)] =
        Some(crate::natives::bif::dt_append_vm_tag_data_1);
    table[bif_index("erlang", "dt_spread_tag", 1)] = Some(crate::natives::bif::dt_spread_tag_1);
    table[bif_index("erlang", "dt_restore_tag", 1)] = Some(crate::natives::bif::dt_restore_tag_1);
    table[bif_index("erts_internal", "spawn_system_process", 3)] =
        Some(crate::natives::erl_init::erts_internal_spawn_system_process_3);
    table[bif_index("erlang", "spawn_link", 3)] = Some(crate::natives::bif::spawn_link_3);
    table[bif_index("erlang", "spawn_opt", 4)] = Some(crate::natives::bif::spawn_opt_4);
    table[bif_index("erts_internal", "spawn_request", 4)] =
        Some(crate::natives::bif::erts_internal_spawn_request_4);
    table[bif_index("erlang", "spawn_request_abandon", 1)] =
        Some(crate::natives::bif::spawn_request_abandon_1);
    table[bif_index("erlang", "alias", 1)] = Some(crate::natives::bif::alias_1);
    table[bif_index("erlang", "unalias", 1)] = Some(crate::natives::bif::unalias_1);
    table[bif_index("erlang", "send_after", 3)] = Some(erl_hl_timer::send_after_3);
    table[bif_index("erlang", "send_after", 4)] = Some(erl_hl_timer::send_after_4);
    table[bif_index("erlang", "start_timer", 3)] = Some(erl_hl_timer::start_timer_3);
    table[bif_index("erlang", "start_timer", 4)] = Some(erl_hl_timer::start_timer_4);
    table[bif_index("erlang", "cancel_timer", 1)] = Some(erl_hl_timer::cancel_timer_1);
    table[bif_index("erlang", "cancel_timer", 2)] = Some(erl_hl_timer::cancel_timer_2);
    table[bif_index("erlang", "read_timer", 1)] = Some(erl_hl_timer::read_timer_1);
    table[bif_index("erlang", "read_timer", 2)] = Some(erl_hl_timer::read_timer_2);
    table[bif_index("erlang", "has_prepared_code_on_load", 1)] =
        Some(crate::natives::code::has_prepared_code_on_load_1);
    table[bif_index("erts_internal", "prepare_loading", 2)] =
        Some(crate::natives::code::erts_internal_prepare_loading_2);
    table[bif_index("erlang", "finish_loading", 1)] = Some(crate::natives::code::finish_loading_1);
    table[bif_index("erlang", "delete_module", 1)] = Some(crate::natives::code::delete_module_1);
    table[bif_index("erts_internal", "purge_module", 2)] =
        Some(crate::natives::code::erts_internal_purge_module_2);
    table[bif_index("erts_internal", "check_process_code", 1)] =
        Some(crate::natives::code::erts_internal_check_process_code_1);
    table[bif_index("erts_internal", "check_dirty_process_code", 2)] =
        Some(crate::natives::code::erts_internal_check_dirty_process_code_2);
    table[bif_index("erlang", "finish_after_on_load", 2)] =
        Some(crate::natives::code::finish_after_on_load_2);
    table[bif_index("erts_internal", "beamfile_chunk", 2)] =
        Some(crate::natives::code::erts_internal_beamfile_chunk_2);
    table[bif_index("erts_internal", "beamfile_module_md5", 1)] =
        Some(crate::natives::code::erts_internal_beamfile_module_md5_1);
    table[bif_index("code", "get_debug_info", 1)] =
        Some(crate::natives::code::code_get_debug_info_1);
    table[bif_index("erts_literal_area_collector", "send_copy_request", 3)] =
        Some(crate::natives::code::erts_literal_area_collector_send_copy_request_3);
    table[bif_index("erts_literal_area_collector", "release_area_switch", 0)] =
        Some(crate::natives::code::erts_literal_area_collector_release_area_switch_0);
    table[bif_index("erlang", "load_nif", 2)] = Some(crate::natives::nif::load_nif_2);
    table[bif_index("erlang", "nodes", 0)] = Some(crate::natives::node::nodes_0);
    table[bif_index("erlang", "nodes", 2)] = Some(crate::natives::node::nodes_2);
    table[bif_index("erlang", "halt", 2)] = Some(crate::natives::node::halt_2);
    table[bif_index("erlang", "system_flag", 2)] = Some(crate::natives::sys::system_flag_2);
    table[bif_index("erlang", "display", 1)] = Some(crate::natives::sys::display_1);
    table[bif_index("erlang", "display_string", 2)] =
        Some(crate::natives::erl_dirty_bif_wrap::schedule_dirty_cpu_display_string_2);
    table[bif_index("erts_internal", "term_to_string", 2)] =
        Some(crate::natives::sys::term_to_string_2);
    table[bif_index("erts_internal", "scheduler_wall_time", 1)] =
        Some(crate::natives::sys::scheduler_wall_time_1);
    table[bif_index("erts_internal", "processes_next", 1)] =
        Some(crate::natives::proc::processes_next_1);
    table[bif_index("erts_internal", "open_port", 2)] =
        Some(crate::natives::erl_bif_port::erts_internal_open_port_2);
    table[bif_index("erts_internal", "port_command", 3)] =
        Some(crate::natives::erl_bif_port::erts_internal_port_command_3);
    table[bif_index("erts_internal", "port_call", 3)] =
        Some(crate::natives::erl_bif_port::erts_internal_port_call_3);
    table[bif_index("erts_internal", "port_control", 3)] =
        Some(crate::natives::erl_bif_port::erts_internal_port_control_3);
    table[bif_index("erts_internal", "port_close", 1)] =
        Some(crate::natives::erl_bif_port::erts_internal_port_close_1);
    table[bif_index("erts_internal", "port_connect", 2)] =
        Some(crate::natives::erl_bif_port::erts_internal_port_connect_2);
    table[bif_index("erts_internal", "port_info", 1)] =
        Some(crate::natives::erl_bif_port::erts_internal_port_info_1);
    table[bif_index("erts_internal", "port_info", 2)] =
        Some(crate::natives::erl_bif_port::erts_internal_port_info_2);
    table[bif_index("erlang", "port_set_data", 2)] =
        Some(crate::natives::erl_bif_port::port_set_data_2);
    table[bif_index("erlang", "port_get_data", 1)] =
        Some(crate::natives::erl_bif_port::port_get_data_1);
    table[bif_index("erlang", "decode_packet", 3)] =
        Some(crate::natives::erl_bif_port::decode_packet_3);
    table[bif_index("erts_internal", "suspend_process", 2)] =
        Some(crate::natives::erl_process::erts_internal_suspend_process_2);
    table[bif_index("erlang", "resume_process", 1)] =
        Some(crate::natives::erl_process::resume_process_1);
    table[bif_index("erts_internal", "is_process_executing_dirty", 1)] =
        Some(crate::natives::erl_process::erts_internal_is_process_executing_dirty_1);
    table[bif_index("erts_internal", "no_aux_work_threads", 0)] =
        Some(crate::natives::erl_process::erts_internal_no_aux_work_threads_0);
    table[bif_index("erts_internal", "request_system_task", 3)] =
        Some(crate::natives::erl_process::erts_internal_request_system_task_3);
    table[bif_index("erts_internal", "request_system_task", 4)] =
        Some(crate::natives::erl_process::erts_internal_request_system_task_4);
    table[bif_index("erts_internal", "dist_spawn_request", 4)] =
        Some(crate::natives::erl_bif_dist::erts_internal_dist_spawn_request_4);
    table[bif_index("erlang", "nodes", 1)] = Some(crate::natives::node::nodes_1);
    table[bif_index("erlang", "setnode", 2)] = Some(crate::natives::node::setnode_2);
    table[bif_index("erlang", "monitor_node", 2)] = Some(crate::natives::node::monitor_node_2);
    table[bif_index("erlang", "monitor_node", 3)] = Some(crate::natives::node::monitor_node_3);
    table[bif_index("erlang", "dist_get_stat", 1)] = Some(crate::dist::dist_get_stat_1);
    table[bif_index("erlang", "dist_ctrl_get_data", 1)] =
        Some(crate::natives::erl_bif_dist::dist_ctrl_get_data_1);
    table[bif_index("erlang", "dist_ctrl_put_data", 2)] =
        Some(crate::natives::erl_bif_dist::dist_ctrl_put_data_2);
    table[bif_index("erlang", "dist_ctrl_get_opt", 2)] = Some(crate::dist::dist_ctrl_get_opt_2);
    table[bif_index("erlang", "dist_ctrl_set_opt", 3)] = Some(crate::dist::dist_ctrl_set_opt_3);
    table[bif_index("erlang", "dist_ctrl_input_handler", 2)] =
        Some(crate::dist::dist_ctrl_input_handler_2);
    table[bif_index("erlang", "dist_ctrl_get_data_notification", 1)] =
        Some(crate::dist::dist_ctrl_get_data_notification_1);
    table[bif_index("erts_internal", "get_dflags", 0)] =
        Some(crate::dist::erts_internal_get_dflags_0);
    table[bif_index("erts_internal", "get_creation", 0)] =
        Some(crate::dist::erts_internal_get_creation_0);
    table[bif_index("erts_internal", "new_connection", 1)] =
        Some(crate::dist::erts_internal_new_connection_1);
    table[bif_index("erts_internal", "abort_pending_connection", 2)] =
        Some(crate::dist::erts_internal_abort_pending_connection_2);
    table[bif_index("erts_internal", "create_dist_channel", 3)] =
        Some(crate::dist::erts_internal_create_dist_channel_3);
    table[bif_index("net_kernel", "dflag_unicode_io", 1)] =
        Some(crate::dist::net_kernel_dflag_unicode_io_1);
    table[bif_index("erlang", "seq_trace", 2)] = Some(crate::natives::erl_bif_trace::seq_trace_2);
    table[bif_index("erlang", "seq_trace_info", 1)] =
        Some(crate::natives::erl_bif_trace::seq_trace_info_1);
    table[bif_index("erlang", "seq_trace_print", 1)] =
        Some(crate::natives::erl_bif_trace::seq_trace_print_1);
    table[bif_index("erlang", "seq_trace_print", 2)] =
        Some(crate::natives::erl_bif_trace::seq_trace_print_2);
    table[bif_index("erlang", "system_profile", 0)] =
        Some(crate::natives::erl_bif_trace::system_profile_0);
    table[bif_index("erlang", "system_profile", 2)] =
        Some(crate::natives::erl_bif_trace::system_profile_2);
    table[bif_index("erlang", "trace_info", 2)] = Some(crate::natives::erl_bif_trace::trace_info_2);
    table[bif_index("erts_internal", "trace", 3)] =
        Some(crate::natives::erl_bif_trace::erts_internal_trace_3);
    table[bif_index("erts_internal", "trace", 4)] =
        Some(crate::natives::erl_bif_trace::erts_internal_trace_4);
    table[bif_index("erts_internal", "trace_pattern", 3)] =
        Some(crate::natives::erl_bif_trace::erts_internal_trace_pattern_3);
    table[bif_index("erts_internal", "trace_pattern", 4)] =
        Some(crate::natives::erl_bif_trace::erts_internal_trace_pattern_4);
    table[bif_index("erts_internal", "trace_info", 3)] =
        Some(crate::natives::erl_bif_trace::erts_internal_trace_info_3);
    table[bif_index("erts_internal", "system_monitor", 1)] =
        Some(crate::natives::erl_bif_trace::erts_internal_system_monitor_1);
    table[bif_index("erts_internal", "system_monitor", 3)] =
        Some(crate::natives::erl_bif_trace::erts_internal_system_monitor_3);
    table[bif_index("erts_internal", "trace_session_create", 3)] =
        Some(crate::natives::erl_bif_trace::erts_internal_trace_session_create_3);
    table[bif_index("erts_internal", "trace_session_destroy", 1)] =
        Some(crate::natives::erl_bif_trace::erts_internal_trace_session_destroy_1);
    table[bif_index("erlang", "trace_delivered", 1)] =
        Some(crate::natives::erl_bif_trace::trace_delivered_1);
    table[bif_index("erts_trace_cleaner", "check", 0)] =
        Some(crate::natives::erl_bif_trace::erts_trace_cleaner_check_0);
    table[bif_index("erts_trace_cleaner", "send_trace_clean_signal", 1)] =
        Some(crate::natives::erl_bif_trace::erts_trace_cleaner_send_trace_clean_signal_1);
    table
};

#[cfg(test)]
mod tests {
    use crate::natives::external;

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
            similar_asserts::assert_eq!(
                arinsal_spec::bif_lookup("erlang", function, 1)
                    .map(|bif| super::function(i32::from(bif.index)))
                    .filter(|&address| address != 0),
                Some(expected)
            );
        }
        similar_asserts::assert_eq!(
            arinsal_spec::bif_lookup("erlang", "term_to_binary", 2)
                .map(|bif| super::function(i32::from(bif.index)))
                .filter(|&address| address != 0),
            Some(bif!(external::term_to_binary_2))
        );
        similar_asserts::assert_eq!(
            arinsal_spec::bif_lookup("erlang", "binary_to_term", 2)
                .map(|bif| super::function(i32::from(bif.index)))
                .filter(|&address| address != 0),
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
            similar_asserts::assert_eq!(
                arinsal_spec::bif_lookup("records", function, arity)
                    .map(|bif| super::function(i32::from(bif.index)))
                    .filter(|&address| address != 0),
                Some(expected)
            );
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
            similar_asserts::assert_eq!(
                arinsal_spec::bif_lookup("re", function, arity)
                    .map(|bif| super::function(i32::from(bif.index)))
                    .filter(|&address| address != 0),
                Some(expected)
            );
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
            similar_asserts::assert_eq!(
                arinsal_spec::bif_lookup("code", function, arity)
                    .map(|bif| super::function(i32::from(bif.index)))
                    .filter(|&address| address != 0),
                Some(expected)
            );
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
            similar_asserts::assert_eq!(
                arinsal_spec::bif_lookup("erts_debug", function, arity)
                    .map(|bif| super::function(i32::from(bif.index)))
                    .filter(|&address| address != 0),
                Some(expected)
            );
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
            similar_asserts::assert_eq!(
                arinsal_spec::bif_lookup("erts_internal", function, arity)
                    .map(|bif| super::function(i32::from(bif.index)))
                    .filter(|&address| address != 0),
                Some(expected)
            );
            assert!(super::has_function("erts_internal", function, arity));
        }
        similar_asserts::assert_eq!(
            arinsal_spec::bif_lookup("erlang", "process_info", 2)
                .map(|bif| super::function(i32::from(bif.index)))
                .filter(|&address| address != 0),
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
            similar_asserts::assert_eq!(
                arinsal_spec::bif_lookup("os", function, arity)
                    .map(|bif| super::function(i32::from(bif.index)))
                    .filter(|&address| address != 0),
                Some(expected)
            );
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
            similar_asserts::assert_eq!(
                arinsal_spec::bif_lookup(module, function, arity)
                    .map(|bif| super::function(i32::from(bif.index)))
                    .filter(|&address| address != 0),
                Some(expected)
            );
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
            similar_asserts::assert_eq!(
                arinsal_spec::bif_lookup(module, function, arity)
                    .map(|bif| super::function(i32::from(bif.index)))
                    .filter(|&address| address != 0),
                Some(expected)
            );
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
            similar_asserts::assert_eq!(
                arinsal_spec::bif_lookup("erl_ddll", function, arity)
                    .map(|bif| super::function(i32::from(bif.index)))
                    .filter(|&address| address != 0),
                Some(expected)
            );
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
            similar_asserts::assert_eq!(
                arinsal_spec::bif_lookup(module, function, arity)
                    .map(|bif| super::function(i32::from(bif.index)))
                    .filter(|&address| address != 0),
                Some(expected)
            );
            assert!(super::is_body(expected));
            assert!(super::has_function(module, function, arity));
        }
        assert!(
            arinsal_spec::bif_lookup("erlang", "call_on_load_function", 1)
                .map(|bif| super::function(i32::from(bif.index)))
                .filter(|&address| address != 0)
                .is_some()
        );
    }

    #[test]
    fn string_list_to_float_has_a_direct_bif_table_body() {
        let expected = bif!(crate::natives::bif::string_list_to_float_1);
        similar_asserts::assert_eq!(
            arinsal_spec::bif_lookup("string", "list_to_float", 1)
                .map(|bif| super::function(i32::from(bif.index)))
                .filter(|&address| address != 0),
            Some(expected)
        );
        assert!(super::is_body(expected));
    }

    #[test]
    fn nif_error_exports_have_direct_bif_table_bodies() {
        similar_asserts::assert_eq!(
            arinsal_spec::bif_lookup("erlang", "nif_error", 1)
                .map(|bif| super::function(i32::from(bif.index)))
                .filter(|&address| address != 0),
            Some(bif!(crate::natives::bif::nif_error_1))
        );
        similar_asserts::assert_eq!(
            arinsal_spec::bif_lookup("erlang", "nif_error", 2)
                .map(|bif| super::function(i32::from(bif.index)))
                .filter(|&address| address != 0),
            Some(bif!(crate::natives::bif::nif_error_2))
        );
    }

    #[test]
    fn dirty_process_handle_signals_has_a_direct_bif_table_body() {
        let expected = bif!(crate::natives::erl_proc_sig_queue::dirty_process_handle_signals_1);
        similar_asserts::assert_eq!(
            arinsal_spec::bif_lookup("erts_internal", "dirty_process_handle_signals", 1)
                .map(|bif| super::function(i32::from(bif.index)))
                .filter(|&address| address != 0),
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
            similar_asserts::assert_eq!(
                arinsal_spec::bif_lookup("erts_internal", function, arity)
                    .map(|bif| super::function(i32::from(bif.index)))
                    .filter(|&address| address != 0),
                Some(expected)
            );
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
            similar_asserts::assert_eq!(
                arinsal_spec::bif_lookup(module, function, arity)
                    .map(|bif| super::function(i32::from(bif.index)))
                    .filter(|&address| address != 0),
                Some(expected)
            );
            assert!(super::is_body(expected));
        }
    }

    #[test]
    fn dist_control_data_exports_have_direct_bif_table_bodies() {
        similar_asserts::assert_eq!(
            arinsal_spec::bif_lookup("erlang", "dist_ctrl_get_data", 1)
                .map(|bif| super::function(i32::from(bif.index)))
                .filter(|&address| address != 0),
            Some(bif!(crate::natives::erl_bif_dist::dist_ctrl_get_data_1))
        );
        similar_asserts::assert_eq!(
            arinsal_spec::bif_lookup("erlang", "dist_ctrl_put_data", 2)
                .map(|bif| super::function(i32::from(bif.index)))
                .filter(|&address| address != 0),
            Some(bif!(crate::natives::erl_bif_dist::dist_ctrl_put_data_2))
        );
    }
}
