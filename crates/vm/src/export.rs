//! The export table: one `Export` per MFA, entered in the export table of each code index.
//!
//! Port of erts/emulator/beam/export.c and erl_code_staged.h, OTP-29.1.1. The export table of
//! a code index is [`crate::load::ExportIndex`] inside that index's
//! [`crate::load::CodeTables`]; its entries point at the node's shared `Export` object
//! ([`ExportEntry`], `addresses[ERTS_NUM_CODE_IX]` first), as the per-index entries of one
//! export blob do in erts. A staging area copies the active tables and the active address of
//! every export (`export_stage`); the loader then enters the module's exports and imports in
//! the staging table and writes `addresses[staging_ix]`, and the commit makes both active.

use std::sync::Arc;

use arinsal_term::ExportEntry;
use arinsal_term::{Atom, OP_CALL_ERROR_HANDLER, OP_I_GENERIC_BREAKPOINT, TRAMPOLINE_NONE};

use crate::code_ix::erts_active_code_ix;

type Mfa = (Atom, Atom, u32);

/// `erts_find_export_entry`: the export of `mfa` in the export table of `code_ix`.
///
/// Runs on a thread covered by the code indexes' thread progress (a scheduler).
// Port of erts/emulator/beam/export.c:154-169 (erts_find_export_entry), OTP-29.1.1.
pub(crate) fn find_export_entry(
    code: &crate::code_ix::CodeIndexes,
    mfa: Mfa,
    code_ix: usize,
) -> Option<&'static ExportEntry> {
    if code_ix >= arinsal_term::ERTS_ADDRESSV_SIZE {
        return None;
    }
    code.with_tables_for_code_ix(code_ix, |tables| tables.exports.dispatch(mfa))
        .flatten()
}

/// `erts_active_export_entry`: the export of `mfa` in the active export table.
// Port of erts/emulator/beam/export.h:175-181 (erts_active_export_entry), OTP-29.1.1.
pub(crate) fn active_export_entry(mfa: Mfa) -> Option<&'static Arc<ExportEntry>> {
    crate::code_ix::global().with_active_tables(|tables| tables.exports.find_arc(mfa))
}

/// `erts_export_get_or_make_stub`: the export of `mfa`, or a new stub entering the export
/// trampoline (whose call runs the error handler) entered in the export table.
// Port of erts/emulator/beam/export.c:228-242 (erts_export_get_or_make_stub), OTP-29.1.1.
pub(crate) fn export_get_or_make_stub(mfa: Mfa) -> Arc<ExportEntry> {
    Arc::clone(export_entry_or_stub(mfa))
}

/// Link-time table entry point called by term and ETF construction.
// Port of erts/emulator/beam/export.c:228-242 (erts_export_get_or_make_stub), OTP-29.1.1.
#[unsafe(no_mangle)]
pub extern "Rust" fn erts_export_get_or_make_stub(
    module: Atom,
    function: Atom,
    arity: u32,
) -> Arc<ExportEntry> {
    export_get_or_make_stub((module, function, arity))
}

/// [`export_get_or_make_stub`] returning the table's shared owner.
pub(crate) fn export_entry_or_stub(mfa: Mfa) -> &'static Arc<ExportEntry> {
    if let Some(export) = active_export_entry(mfa) {
        return export;
    }
    let mut canonical = None;
    crate::code_ix::global().update_active(|tables| {
        let export = canonical.unwrap_or_else(|| {
            tables
                .exports
                .find_arc(mfa)
                .unwrap_or_else(|| crate::beamasm_integration::new_export(mfa))
        });
        canonical = Some(export);
        tables.exports.put_export(mfa, export);
    });
    canonical.expect("the code-index export table inserted the export")
}

/// The shared `beam_export_trampoline` every export enters while its trampoline is active.
fn export_trampoline() -> usize {
    crate::beam_jit_main::beam_export_trampoline()
}

/// `erts_activate_export_trampoline`: code index `ix` of `ep` enters the export trampoline.
// Port of erts/emulator/beam/export.h:148-160, OTP-29.1.1.
pub(crate) fn activate_export_trampoline(ep: &ExportEntry, ix: usize) {
    ep.set_address(ix, export_trampoline());
}

/// `erts_is_export_trampoline_active`.
// Port of erts/emulator/beam/export.h:162-172, OTP-29.1.1.
pub(crate) fn is_export_trampoline_active(ep: &ExportEntry, ix: usize) -> bool {
    ep.address(ix) == export_trampoline()
}

/// Whether calls through `ep` hit a global call breakpoint (`op_i_generic_breakpoint` in its
/// trampoline).
pub(crate) fn has_export_breakpoint(ep: &ExportEntry) -> bool {
    ep.trampoline_op() == OP_I_GENERIC_BREAKPOINT
}

/// `export_start_staging`: the staging code index starts with the active address of every
/// export of the active table.
// Port of erts/emulator/beam/export.c:100-106 (export_stage) and erl_code_staged.h
// (start_staging), OTP-29.1.1.
pub(crate) fn export_start_staging(
    tables: &crate::load::CodeTables,
    active: usize,
    staging: usize,
) {
    for ep in tables.exports.exports() {
        ep.stage(active, staging);
    }
}

/// Clears the global call breakpoint of an export whose trampoline is active in `ix`,
/// restoring the address it saved.
// Port of erts/emulator/beam/beam_load.c:283-296 and beam_bp.c:904-921
// (erts_clear_all_export_break), OTP-29.1.1.
pub(crate) fn clear_export_break(ep: &ExportEntry, ix: usize) {
    if is_export_trampoline_active(ep, ix) && has_export_breakpoint(ep) {
        ep.set_trampoline_op(TRAMPOLINE_NONE);
        ep.set_address(ix, ep.trampoline_address());
        ep.set_trampoline_address(0);
    }
}

/// `delete_code`: every export of `module` in the staging table `ix` enters the error handler.
// Port of erts/emulator/beam/beam_bif_load.c:2407-2445 (delete_code), OTP-29.1.1.
pub(crate) fn delete_code(tables: &crate::load::CodeTables, module: Atom, ix: usize) {
    for ep in tables.exports.exports_of(module) {
        if is_export_trampoline_active(ep, ix) && has_export_breakpoint(ep) {
            ep.set_trampoline_op(TRAMPOLINE_NONE);
        }
        ep.set_bif_traced(false);
        ep.set_trampoline_op(OP_CALL_ERROR_HANDLER);
        ep.set_trampoline_address(0);
        activate_export_trampoline(ep, ix);
    }
}

/// The export and import part of `beam_load_finalize_code` for one module.
/// Each exported function's address is written into
/// `addresses[staging_ix]`, or into `trampoline.not_loaded.deferred` for on_load code.
// Port of erts/emulator/beam/jit/asm_load.c:1177-1206 (beam_load_finalize_code), OTP-29.1.1.
pub(crate) fn finish_loading(
    staging: &crate::code_ix::Staging,
    module: &arinsal_loader::Module,
    addresses: &[(Mfa, usize)],
    on_load: bool,
    patch_imports: impl FnOnce(&[&'static Arc<ExportEntry>]),
) {
    let ix = staging.ix();
    let imports = staging.with(|tables| {
        for &(mfa, address) in addresses {
            let ep = export_put(tables, mfa);
            if on_load {
                ep.set_trampoline_address(address);
            } else {
                ep.set_address(ix, address);
            }
        }
        // The imports are entered after the exports: the module may remote-call itself.
        module
            .imports
            .iter()
            .map(|import| {
                export_put(
                    tables,
                    (
                        import.module_atom,
                        import.function_atom,
                        u32::from(import.arity),
                    ),
                )
            })
            .collect::<Vec<_>>()
    });
    // `beamasm_patch_import` of each import, still inside the staging area.
    patch_imports(&imports);
}

/// `erts_export_put` on the staging export table: the export of `mfa`, made as a stub entering
/// the export trampoline when no code index has one yet.
// Port of erts/emulator/beam/export.c:204-226 (erts_export_put), OTP-29.1.1.
fn export_put(tables: &mut crate::load::CodeTables, mfa: Mfa) -> &'static Arc<ExportEntry> {
    let export = tables
        .exports
        .find_arc(mfa)
        .unwrap_or_else(|| crate::beamasm_integration::new_export(mfa));
    tables.exports.put_export(mfa, export);
    export
}

/// The export fix-up of erlang:finish_after_on_load/2. Kept code (`keep`, inside its staging
/// area `ix`) makes each deferred address callable and sends the module's other non-BIF
/// exports to the error handler; dropped code forgets the deferred addresses.
// Port of erts/emulator/beam/beam_bif_load.c:873-938 (erts_internal_finish_after_on_load_2),
// OTP-29.1.1.
pub(crate) fn finish_after_on_load(
    tables: &crate::load::CodeTables,
    module: Atom,
    keep: bool,
    ix: usize,
) {
    for ep in tables.exports.exports_of(module) {
        let deferred = ep.trampoline_address();
        if keep && deferred != 0 {
            ep.set_address(ix, deferred);
            ep.set_trampoline_address(0);
        } else if ep.bif_number() == -1 {
            if keep {
                ep.set_trampoline_op(OP_CALL_ERROR_HANDLER);
                activate_export_trampoline(ep, ix);
            } else {
                ep.set_trampoline_address(0);
            }
        }
    }
}

// The global call breakpoint of an export is installed and removed in place in the active
// code index, never as a staged code change: `trampoline` is written first, and the stages of
// erts_finish_breakpointing, each after a code barrier, switch `addresses[active_code_ix]`.

/// The export part of `erts_set_trace_pattern` turning global tracing on: the trampoline holds
/// `op_i_generic_breakpoint` and the address it continues with, not yet entered.
// Port of erts/emulator/beam/erl_bif_trace.c:2692-2706 (erts_set_trace_pattern), OTP-29.1.1.
pub(crate) fn set_export_trace_breakpoint(ep: &ExportEntry) {
    let ix = erts_active_code_ix();
    if !is_export_trampoline_active(ep, ix) {
        ep.set_trampoline_op(OP_I_GENERIC_BREAKPOINT);
        ep.set_trampoline_address(ep.address(ix));
    }
}

/// `install_exp_breakpoints`: calls through `ep` enter its trampoline.
// Port of erts/emulator/beam/erl_bif_trace.c:2942-2958 (install_exp_breakpoints), OTP-29.1.1.
pub(crate) fn install_exp_breakpoint(ep: &ExportEntry) {
    activate_export_trampoline(ep, erts_active_code_ix());
}

/// `uninstall_exp_breakpoints`: an export no session traces globally (`traced` is false) calls
/// its code again.
// Port of erts/emulator/beam/erl_bif_trace.c:2961-2981 (uninstall_exp_breakpoints),
// OTP-29.1.1.
pub(crate) fn uninstall_exp_breakpoint(ep: &ExportEntry, traced: bool) {
    let ix = erts_active_code_ix();
    if !traced && is_export_trampoline_active(ep, ix) && has_export_breakpoint(ep) {
        ep.set_address(ix, ep.trampoline_address());
    }
}

/// `clean_export_entries`: forgets the breakpoint of a trampoline no call enters any more.
// Port of erts/emulator/beam/erl_bif_trace.c:2983-3003 (clean_export_entries), OTP-29.1.1.
pub(crate) fn clean_export_entry(ep: &ExportEntry) {
    if !is_export_trampoline_active(ep, erts_active_code_ix()) && has_export_breakpoint(ep) {
        ep.set_trampoline_op(TRAMPOLINE_NONE);
        ep.set_trampoline_address(0);
    }
}
