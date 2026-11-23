//! Native functions (BIFs and NIF bindings that need the VM or the calling
//! process), grouped by erts family.
//!
//! Each family is one file with a function of type [`NativeFamily`] that
//! returns `None` for calls it does not implement. Adding a family means adding
//! its module below and one line to [`FAMILIES`].

pub(crate) mod beam_bif_load;
pub(crate) mod beam_bp;
pub(crate) mod beam_debug;
pub(crate) mod bif;
pub(crate) mod bif_phash2;
pub(crate) mod binary;
pub(crate) mod erl_arith;
pub(crate) mod erl_bif_atomics;
pub(crate) mod erl_bif_binary;
pub(crate) mod erl_bif_chksum;
pub(crate) mod erl_bif_coverage;
pub(crate) mod erl_bif_ddll;
pub(crate) mod erl_bif_dist;
pub(crate) mod erl_bif_guard;
pub(crate) mod erl_bif_info;
pub(crate) mod erl_bif_lists;
pub(crate) mod erl_bif_op;
pub(crate) mod erl_bif_os;
pub(crate) mod erl_bif_port;
pub(crate) mod erl_bif_re;
pub(crate) mod erl_bif_trace;
pub(crate) mod erl_bif_unique;
pub(crate) mod erl_cpu_topology;
pub(crate) mod erl_db;
pub(crate) mod erl_debugger;
pub(crate) mod erl_dirty_bif_wrap;
pub(crate) mod erl_hl_timer;
pub(crate) mod erl_init;
pub(crate) mod erl_iolist;
pub(crate) mod erl_iolist_generic;
pub(crate) mod erl_map;
pub(crate) mod erl_nif;
pub(crate) mod erl_proc_sig_queue;
pub(crate) mod erl_time_sup;
// Port of erts/emulator/beam/erl_math.c, OTP-29.1.1.
pub(crate) mod erl_math;
pub(crate) mod erl_process;
pub(crate) mod erl_process_dict;
pub(crate) mod erl_ptab;
pub(crate) mod erl_record;
pub(crate) mod erl_unicode;
pub(crate) mod erl_unicode_atom;
mod erl_unicode_normalize;
pub(crate) mod erts_debug;
pub(crate) mod external;
pub(crate) mod external_dec;
pub(crate) mod external_dec_size;
pub(crate) mod external_dec_term;
pub(crate) mod external_dist;
pub(crate) mod misc;
pub(crate) mod register;
pub(crate) mod sys;

/// `table` contains `module:function/arity`.
pub(crate) fn listed(table: &[(&str, &str, u8)], module: &str, function: &str, arity: u8) -> bool {
    table
        .iter()
        .any(|&(item_module, item_function, item_arity)| {
            item_module == module && item_function == function && item_arity == arity
        })
}

pub(crate) mod code;
pub(crate) mod ets;
pub(crate) mod maps;
pub(crate) mod nif;
pub(crate) mod tty;

pub(crate) mod node;
pub(crate) mod proc;
pub(crate) mod raw;

/// Initialize the static exports owned by erts modules before any process can trap to them.
// Port of the per-module init functions that call `erts_init_trap_export`, OTP-29.1.1.
pub(crate) fn init_trap_exports() {
    sys::init_trap_exports();
    code::init_trap_exports();
    erl_bif_chksum::init_trap_exports();
    erl_bif_guard::init_trap_exports();
    erl_bif_info::init_trap_exports();
    sys::alloc_info::init_trap_exports();
    erl_bif_re::init_trap_exports();
    erl_ptab::init_trap_exports();
    external::init_trap_exports();
    binary::init_trap_exports();
    erl_bif_binary::init_trap_exports();
    erl_iolist::init_trap_exports();
    erl_unicode::init_trap_exports();
    erl_map::init_trap_exports();
    erl_db::init_trap_exports();
    ets::init_trap_exports();
    erl_time_sup::init_trap_exports();
    crate::signals::init_trap_exports();
}

/// Every process-aware native the VM families dispatch, deduplicated.
pub fn implemented_natives() -> &'static [(&'static str, &'static str, u8)] {
    use std::sync::OnceLock;
    static ALL: OnceLock<Vec<(&'static str, &'static str, u8)>> = OnceLock::new();
    ALL.get_or_init(|| {
        let mut entries = Vec::new();
        for table in [nif::IMPLEMENTED, proc::IMPLEMENTED] {
            for entry in table {
                if !entries.contains(entry) {
                    entries.push(*entry);
                }
            }
        }
        entries.sort_unstable();
        entries
    })
    .as_slice()
}

#[cfg_attr(not(test), allow(dead_code))]
fn family_dispatches(module: &str, function: &str, arity: u8) -> bool {
    nif::recognizes(module, function, arity) || proc::recognizes(module, function, arity)
}

/// The family's handler table (or lookup) accepts this MFA. Name-gated families
/// admit the function name from the same `IMPLEMENTED` slice `call` reads.
#[cfg_attr(not(test), allow(dead_code))]
fn handler_agrees(module: &str, function: &str, arity: u8) -> bool {
    if nif::recognizes(module, function, arity) {
        return nif::handler(module, function, arity).is_some();
    }
    proc::recognizes(module, function, arity)
}

/// `(ImportClass, 0)` of every bif.tab entry, indexed by `bif_number`.
///
/// Port of erts/emulator/beam/erl_bif_table.c (`bif_table`, one entry per bif.tab line, found by
/// `Export.bif_number`), OTP-29.1.1. A call that names a BIF reads its entry here; the per-family
/// name tables only build it once.
fn native_table() -> &'static [(arinsal_loader::ImportClass, usize)] {
    use std::sync::OnceLock;
    static TABLE: OnceLock<Vec<(arinsal_loader::ImportClass, usize)>> = OnceLock::new();
    TABLE.get_or_init(|| {
        let mut table = vec![(arinsal_loader::ImportClass::Remote, 0); crate::bif_table::BIF_SIZE];
        for line in include_str!("../../../../spec/otp-29.1.1/bif.tab").lines() {
            let Some((module, function, arity)) = crate::load::parse_bif_mfa(line) else {
                continue;
            };
            if let Some(spec) = arinsal_spec::bif_lookup(&module, &function, arity) {
                table[usize::from(spec.index)] = classify_by_name(&module, &function, arity);
            }
        }
        table
    })
}

/// `bif_number`-indexed native classification for an import whose export is already present.
// Port of erts/emulator/beam/jit/beam_jit_main.cpp (`install_bifs`): the export's BIF index
// selects the corresponding BIF table row.
pub(crate) fn bif_classification(bif_number: i32) -> Option<(arinsal_loader::ImportClass, usize)> {
    usize::try_from(bif_number)
        .ok()
        .and_then(|index| native_table().get(index).copied())
}

/// Classify an import once, at load.
pub(crate) fn classify(
    module: &str,
    function: &str,
    arity: u8,
) -> (arinsal_loader::ImportClass, usize) {
    if let Some(spec) = arinsal_spec::bif_lookup(module, function, arity)
        && usize::from(spec.index) < crate::bif_table::BIF_SIZE
    {
        return native_table()[usize::from(spec.index)];
    }
    classify_by_name(module, function, arity)
}

/// Classify an import by name: the generator of [`native_table`], and the lookup of a native
/// that is not in bif.tab.
fn classify_by_name(
    module: &str,
    function: &str,
    arity: u8,
) -> (arinsal_loader::ImportClass, usize) {
    use arinsal_loader::ImportClass;
    // Port of erts/emulator/beam/erl_bif_table.c (`bif_table[].f`): a bif.tab body is the
    // table entry. Hidden `erts_init_trap_export` BIFs are `trampoline.bif.address`, not a
    // family name table. Family tables are only for MFAs erts puts in neither.
    if crate::bif_table::special(module, function, arity).is_some()
        || crate::bif_table::trap_function(module, function, arity).is_some()
    {
        return (ImportClass::Native, 0);
    }
    if nif::recognizes(module, function, arity) || proc_claims(module, function, arity) {
        return (ImportClass::Native, 0);
    }
    if is_dynamic(module) {
        return (ImportClass::Dynamic, 0);
    }
    if arinsal_spec::bif_lookup(module, function, arity).is_some() {
        return (ImportClass::Unsupported, 0);
    }
    (ImportClass::Remote, 0)
}

/// Natives whose result depends on VM state, or miss-path side effects that
/// must still run (conditional `erl_tracer`).
fn is_dynamic(module: &str) -> bool {
    module == "erl_tracer"
}

fn proc_claims(module: &str, function: &str, arity: u8) -> bool {
    if module != "erlang" && module != "erts_internal" {
        return false;
    }
    if matches!(
        function,
        "spawn_request" | "dist_spawn_request" | "processes_next" | "trace"
    ) && module != "erts_internal"
    {
        return false;
    }
    listed(proc::IMPLEMENTED, module, function, arity)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_generated_bif_has_a_direct_table_body() {
        for bif in arinsal_spec::BIFS {
            let body = crate::bif_table::special(bif.module, bif.name, bif.arity);
            assert!(
                body.is_some_and(crate::bif_table::is_body),
                "{}:{}/{} has no direct bif_table body",
                bif.module,
                bif.name,
                bif.arity
            );
        }
    }

    #[test]
    fn former_executor_bifs_are_direct_table_bodies() {
        let former_executor = [
            ("erts_debug", "breakpoint", 2),
            ("erl_debugger", "supported", 0),
            ("erl_debugger", "instrumentations", 0),
            ("erl_debugger", "toggle_instrumentations", 1),
            ("erl_debugger", "register", 1),
            ("erl_debugger", "unregister", 2),
            ("erl_debugger", "whereis", 0),
            ("erl_debugger", "breakpoint", 3),
            ("erl_debugger", "breakpoints", 1),
            ("erl_debugger", "breakpoints", 3),
            ("erl_debugger", "stack_frames", 2),
            ("erl_debugger", "peek_stack_frame_slot", 4),
            ("erl_debugger", "xregs_count", 1),
            ("erl_debugger", "peek_xreg", 3),
            ("erts_internal", "notify_breakpoint_hit", 3),
            ("erlang", "hibernate", 3),
            ("erlang", "call_on_load_function", 1),
            ("erts_internal", "dist_spawn_request", 4),
        ];
        let implemented = implemented_natives();
        let mut found = 0;
        for bif in arinsal_spec::BIFS {
            let mfa = (bif.module, bif.name, bif.arity);
            if former_executor.contains(&mfa) {
                found += 1;
                let body = crate::bif_table::special(bif.module, bif.name, bif.arity);
                assert!(body.is_some_and(crate::bif_table::is_body), "{mfa:?}");
                assert!(
                    !implemented.contains(&mfa),
                    "{mfa:?} remains in an executor family"
                );
            }
        }
        assert_eq!(
            found,
            former_executor.len(),
            "stale generated-BIF inventory"
        );
    }

    #[test]
    fn erlang_port_wrappers_use_the_preloaded_module_code() {
        for (function, arity) in [
            ("open_port", 2),
            ("port_close", 1),
            ("port_command", 2),
            ("port_command", 3),
            ("port_connect", 2),
            ("port_info", 1),
            ("port_info", 2),
        ] {
            assert!(
                !implemented_natives().contains(&("erlang", function, arity)),
                "erlang:{function}/{arity} must run its preloaded wrapper"
            );
        }
        assert!(
            !implemented_natives().contains(&("erts_internal", "port_command", 2)),
            "OTP 29.1.1 does not export or implement erts_internal:port_command/2"
        );
        for (function, arity) in [
            ("open_port", 2),
            ("port_close", 1),
            ("port_command", 3),
            ("port_connect", 2),
            ("port_control", 3),
            ("port_call", 3),
            ("port_info", 1),
            ("port_info", 2),
        ] {
            assert!(
                !implemented_natives().contains(&("erts_internal", function, arity)),
                "erts_internal:{function}/{arity} is bif_table, not the executor family"
            );
        }
        assert!(!implemented_natives().contains(&("erlang", "port_get_data", 1)));
        assert!(!implemented_natives().contains(&("erlang", "port_set_data", 2)));
    }

    #[test]
    fn decode_packet_is_called_from_native_code_like_a_plain_bif() {
        assert!(crate::bif_table::special("erlang", "decode_packet", 3).is_some());
        assert!(crate::bif_table::special("erlang", "decode_packet", 2).is_none());
    }

    #[test]
    fn listed_natives_are_dispatched_by_their_family() {
        for &(module, function, arity) in implemented_natives() {
            assert!(
                family_dispatches(module, function, arity),
                "{module}:{function}/{arity} is listed but no family recognizes it"
            );
            assert!(
                handler_agrees(module, function, arity),
                "{module}:{function}/{arity} is listed but its family does not dispatch it"
            );
        }
    }

    #[test]
    fn classify_uses_bif_table_before_family() {
        for &(module, function, arity) in &[
            ("erts_debug", "copy_shared", 2),
            ("erlang", "process_info", 2),
            ("erlang", "monitor", 2),
            ("erlang", "bif_return_trap", 2),
            ("erts_internal", "prepare_loading", 2),
            ("erlang", "finish_loading", 1),
            ("erlang", "statistics", 1),
            ("erlang", "halt", 2),
            ("erts_internal", "port_command", 3),
        ] {
            let (class, bits) = classify(module, function, arity);
            assert_eq!(class, arinsal_loader::ImportClass::Native);
            assert_eq!(
                bits, 0,
                "{module}:{function}/{arity} must use bif_table or trap_function, not a packed family entry"
            );
        }
    }
}
