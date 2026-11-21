//! Process-aware native functions (BIFs and NIF bindings that need the VM or
//! the calling process), grouped by family. Pure BIFs live in `arinsal-bifs`.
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
pub(crate) mod erl_db;
pub(crate) mod erl_debugger;
pub(crate) mod erl_hl_timer;
pub(crate) mod erl_init;
pub(crate) mod erl_iolist;
pub(crate) mod erl_iolist_generic;
pub(crate) mod erl_map;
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

use crate::{Process, Vm, VmError};
use arinsal_sched::RunCtx;
use arinsal_term::Term;

pub(crate) mod code;
pub(crate) mod ets;
pub(crate) mod maps;
pub(crate) mod nif;
mod nif_load_atoms;
pub(crate) mod tty;

pub(crate) fn static_nif_lookup(
    module: &str,
    function: &str,
    arity: u8,
) -> Option<arinsal_bifs::BifFn> {
    nif::lookup(module, function, arity)
}

/// The static NIF a call of `module:function/arity` from another function reaches directly.
///
/// Port of erts/emulator/beam/erl_nif.c:3437-3477 (static_schedule_dirty_nif and
/// static_schedule_dirty_io_nif), OTP-29.1.1: the dirty flag of a NIF decides the scheduler of
/// every call to it, so a NIF flagged dirty is reached through its function's native body,
/// which moves the process to a dirty scheduler first, and never as a plain BIF.
pub(crate) fn plain_static_nif_lookup(
    module: &str,
    function: &str,
    arity: u8,
) -> Option<arinsal_bifs::BifFn> {
    if crate::native_helpers::static_nif_dirty_class(module, function, arity).is_some() {
        return None;
    }
    static_nif_lookup(module, function, arity)
}
pub(crate) mod node;
pub(crate) mod proc;
pub(crate) mod raw;

/// Initialize the static exports owned by erts modules before any process can trap to them.
// Port of the per-module init functions that call `erts_init_trap_export`, OTP-29.1.1.
pub(crate) fn init_trap_exports() {
    sys::init_trap_exports();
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

/// Arguments passed to a process-aware native. Register windows stay in the scheduler's
/// register array `reg` and are copied only when a legacy family needs a slice.
#[derive(Clone, Copy)]
pub(crate) enum NativeArgs {
    /// `reg[..arity]`: the address of the register array (`esdp->registers`) and the arity.
    #[cfg_attr(
        target_arch = "x86_64",
        allow(
            dead_code,
            reason = "legacy executor apply layer: on x86 only the dirty BIF continuation reached it"
        )
    )]
    Registers(usize, usize),
}

impl NativeArgs {
    /// The first `arity` registers of the scheduler's register array `reg`.
    #[cfg_attr(
        target_arch = "x86_64",
        allow(
            dead_code,
            reason = "legacy executor apply layer: on x86 only the dirty BIF continuation reached it"
        )
    )]
    pub(crate) fn registers(reg: &mut [Term], arity: usize) -> Self {
        Self::Registers(reg.as_mut_ptr() as usize, arity)
    }

    #[inline]
    pub(crate) fn len(self) -> usize {
        match self {
            Self::Registers(_, arity) => arity,
        }
    }

    /// The registers, read when the native asks for them (a collection may have moved them).
    fn register_window<'r>(reg: usize, arity: usize) -> &'r [Term] {
        crate::native_hooks::registers_at(arinsal_beamasm::SchedulerRegisters::from_reg(
            reg as *mut u64,
        ))
        .map_or(&[], |registers| &registers.x_reg_array[..arity])
    }

    pub(crate) fn with_values<R>(
        self,
        process: &mut Process,
        f: impl FnOnce(&mut Process, &[Term]) -> R,
    ) -> R {
        match self {
            Self::Registers(_, 0) => f(process, &[]),
            Self::Registers(reg, arity) if arity <= 8 => {
                let mut values = [Term::NIL; 8];
                values[..arity].copy_from_slice(Self::register_window(reg, arity));
                f(process, &values[..arity])
            }
            Self::Registers(reg, arity) => {
                let values = Self::register_window(reg, arity).to_vec();
                f(process, &values)
            }
        }
    }
}

/// A family of process-aware natives: `None` when `module:function/args.len()`
/// is not one of its functions.
pub(crate) type NativeFamily = fn(
    vm: &mut Vm,
    process: &mut Process,
    ctx: &mut RunCtx<'_, crate::Process>,
    module: &str,
    function: &str,
    args: NativeArgs,
) -> Option<Result<Term, VmError>>;

/// Every process-aware native the VM families and `signals` dispatch, deduplicated.
pub fn implemented_natives() -> &'static [(&'static str, &'static str, u8)] {
    use std::sync::OnceLock;
    static ALL: OnceLock<Vec<(&'static str, &'static str, u8)>> = OnceLock::new();
    ALL.get_or_init(|| {
        let mut entries = Vec::new();
        for table in [
            nif::IMPLEMENTED,
            proc::IMPLEMENTED,
            crate::signals::IMPLEMENTED,
        ] {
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
    nif::recognizes(module, function, arity)
        || proc::recognizes(module, function, arity)
        || crate::signals::recognizes(module, function, arity)
}

/// The family's handler table (or lookup) accepts this MFA. Name-gated families
/// admit the function name from the same `IMPLEMENTED` slice `call` reads.
#[cfg_attr(not(test), allow(dead_code))]
fn handler_agrees(module: &str, function: &str, arity: u8) -> bool {
    if nif::recognizes(module, function, arity) {
        return nif::handler(module, function, arity).is_some();
    }
    if proc::recognizes(module, function, arity)
        || crate::signals::recognizes(module, function, arity)
    {
        return true;
    }
    false
}

/// Process-aware native with the MFA already chosen.
pub(crate) type DirectNative = fn(
    vm: &mut Vm,
    process: &mut Process,
    ctx: &mut RunCtx<'_, crate::Process>,
    args: &[Term],
) -> Result<Term, VmError>;

/// Per-import process-aware entry with its MFA already resolved.
pub(crate) type ResolvedNative = fn(
    vm: &mut Vm,
    process: &mut Process,
    ctx: &mut RunCtx<'_, crate::Process>,
    args: NativeArgs,
) -> Option<Result<Term, VmError>>;

/// One resolved process-aware entry. Family variants still match the name
/// inside that single family; the scan across families happens once, at load.
#[derive(Clone, Copy)]
pub(crate) enum NativeEntry {
    /// Handler that does not look at the MFA again.
    Direct(DirectNative),
    /// Family-specific entry resolved once for this import at load time.
    DirectFamily(NativeFamily),
    /// Entry selected for one import at load time; no MFA is passed at runtime.
    #[cfg_attr(
        target_arch = "x86_64",
        allow(
            dead_code,
            reason = "legacy executor apply layer: on x86 only the dirty BIF continuation reached it"
        )
    )]
    Resolved(ResolvedNative),
}

/// Pack a resolved entry. The two low bits distinguish direct and family entries.
pub(crate) fn pack_native(entry: NativeEntry) -> usize {
    match entry {
        NativeEntry::Direct(fun) => {
            let bits = fun as usize;
            debug_assert_eq!(bits & 3, 0);
            bits | 1
        }
        NativeEntry::DirectFamily(fun) => {
            let bits = fun as usize;
            debug_assert_eq!(bits & 3, 0);
            bits
        }
        NativeEntry::Resolved(fun) => {
            let bits = fun as usize;
            debug_assert_eq!(bits & 3, 0);
            bits | 2
        }
    }
}

/// Inverse of [`pack_native`].
#[cfg_attr(
    target_arch = "x86_64",
    allow(
        dead_code,
        reason = "legacy executor apply layer: on x86 only the dirty BIF continuation reached it"
    )
)]
pub(crate) fn unpack_native(bits: usize) -> Option<NativeEntry> {
    if bits == 0 {
        return None;
    }
    // SAFETY: every nonzero value is produced by `pack_native`; its low bits
    // select the exact function-pointer type and the remaining bits hold it.
    unsafe {
        match bits & 3 {
            1 => Some(NativeEntry::Direct(std::mem::transmute::<
                usize,
                DirectNative,
            >(bits & !3))),
            2 => Some(NativeEntry::Resolved(std::mem::transmute::<
                usize,
                ResolvedNative,
            >(bits & !3))),
            _ => Some(NativeEntry::DirectFamily(std::mem::transmute::<
                usize,
                NativeFamily,
            >(bits))),
        }
    }
}

/// `(ImportClass, packed NativeEntry)` of every bif.tab entry, indexed by `bif_number`.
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
                let has_bif = arinsal_bifs::lookup(&module, &function, arity).is_some();
                table[usize::from(spec.index)] =
                    classify_by_name(&module, &function, arity, has_bif);
            }
        }
        table
    })
}

/// The native entry of `module:function/arity`: the BIF table's when it is a BIF, else the
/// classification of a NIF or Erlang function the runtime implements.
#[cfg_attr(
    target_arch = "x86_64",
    allow(
        dead_code,
        reason = "legacy executor apply layer: on x86 only the dirty BIF continuation reached it"
    )
)]
pub(crate) fn native_entry(
    module: &str,
    function: &str,
    arity: u8,
) -> (arinsal_loader::ImportClass, usize) {
    match arinsal_spec::bif_lookup(module, function, arity) {
        Some(spec) if usize::from(spec.index) < crate::bif_table::BIF_SIZE => {
            native_table()[usize::from(spec.index)]
        }
        _ => classify_by_name(
            module,
            function,
            arity,
            arinsal_bifs::lookup(module, function, arity).is_some(),
        ),
    }
}

/// Classify an import once, at load.
pub(crate) fn classify(
    module: &str,
    function: &str,
    arity: u8,
    has_bif: bool,
) -> (arinsal_loader::ImportClass, usize) {
    if let Some(spec) = arinsal_spec::bif_lookup(module, function, arity)
        && usize::from(spec.index) < crate::bif_table::BIF_SIZE
    {
        return native_table()[usize::from(spec.index)];
    }
    classify_by_name(module, function, arity, has_bif)
}

/// Classify an import by name: the generator of [`native_table`], and the lookup of a native
/// that is not in bif.tab.
fn classify_by_name(
    module: &str,
    function: &str,
    arity: u8,
    has_bif: bool,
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
    if let Some(entry) = resolve(module, function, arity) {
        return (ImportClass::Native, pack_native(entry));
    }
    if is_dynamic(module) {
        return (ImportClass::Dynamic, 0);
    }
    if has_bif {
        return (ImportClass::Pure, 0);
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

/// The family or handler `call_import` would have selected, with signals first.
fn resolve(module: &str, function: &str, arity: u8) -> Option<NativeEntry> {
    if module == "erlang" {
        match (function, arity) {
            ("monitor", 2 | 3) => return Some(NativeEntry::Direct(bif::monitor_executor)),
            ("demonitor", 1 | 2) => return Some(NativeEntry::Direct(bif::demonitor_executor)),
            _ => {}
        }
    }
    if nif::recognizes(module, function, arity) {
        return Some(NativeEntry::DirectFamily(nif::call));
    }
    if proc_claims(module, function, arity) {
        return Some(NativeEntry::DirectFamily(proc::call));
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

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
    fn signal_imports_resolve_to_distinct_entries() {
        let direct = [
            ("erlang", "monitor", 2),
            ("erlang", "monitor", 3),
            ("erlang", "demonitor", 1),
            ("erlang", "demonitor", 2),
        ];
        // Every signal BIF left in this table is a direct executor entry.
        assert!(
            crate::signals::IMPLEMENTED
                .iter()
                .all(|entry| direct.contains(entry))
        );

        for (module, function, arity) in crate::signals::IMPLEMENTED {
            let (class, bits) = classify(module, function, *arity, true);
            assert_eq!(class, arinsal_loader::ImportClass::Native);
            if crate::bif_table::has_function(module, function, *arity) {
                assert_eq!(
                    bits, 0,
                    "{module}:{function}/{arity} is bif_table, not a family entry"
                );
            } else {
                assert_ne!(bits, 0, "{module}:{function}/{arity} has a resolved entry");
            }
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
            let (class, bits) = classify(module, function, arity, true);
            assert_eq!(class, arinsal_loader::ImportClass::Native);
            assert_eq!(
                bits, 0,
                "{module}:{function}/{arity} must use bif_table or trap_function, not a packed family entry"
            );
        }
    }
}
