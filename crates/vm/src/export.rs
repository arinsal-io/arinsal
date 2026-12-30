//! The export table: one `Export` per MFA, entered in the export table of each code index.
//!
//! Port of erts/emulator/beam/export.c and erl_code_staged.h, OTP-29.1.1. The export table of
//! a code index links the per-index entries of shared `Export` blobs.

use arinsal_thr_progress::erts_cache_aligned;
use std::cell::Cell;
use std::sync::atomic::{AtomicUsize, Ordering};

use arinsal_alloc::typed::ErtsAlcType;
use arinsal_term::erl_code_staged::{StagedObject, StagedTable};
use arinsal_term::{Atom, OP_CALL_ERROR_HANDLER, OP_I_GENERIC_BREAKPOINT, TRAMPOLINE_NONE};
use arinsal_term::{ErtsCodeMfa, ExportEntry, Term};

use crate::code_ix::erts_active_code_ix;

mod raw;

pub(crate) use arinsal_term::raw::ExportStatic;
pub(crate) use raw::ExportPtr;

type Mfa = (Atom, Atom, u32);

pub(crate) struct Export;

erts_cache_aligned! {
    static TOTAL_ENTRIES_BYTES: AtomicUsize = AtomicUsize::new(0);
}

impl StagedObject for Export {
    type Object = ExportEntry;
    type Template = arinsal_term::ErtsCodeMfa;
    const TABLE_NAME: &'static str = "export_staged_index";
    const TABLE_SIZE: i32 = 4000;
    const TABLE_LIMIT: i32 = 512 * 1024;
    const OBJECT_ALLOC: ErtsAlcType = ErtsAlcType::EXPORT;
    const TABLE_ALLOC: ErtsAlcType = ErtsAlcType::EXPORT_TABLE;

    fn template(export: &ExportEntry) -> &Self::Template {
        &export.info.mfa
    }

    // Port of export.c (export_hash, export_cmp), OTP-29.1.1.
    fn hash(mfa: &Self::Template) -> u64 {
        (mfa.module.atom_val() * mfa.function.atom_val()) ^ mfa.arity as u64
    }

    fn matches(mfa: &Self::Template, entry: &ExportEntry) -> bool {
        mfa.module == entry.info.mfa.module
            && mfa.function == entry.info.mfa.function
            && mfa.arity == entry.info.mfa.arity
    }

    // Port of export.c (export_init), OTP-29.1.1.
    fn initialize(mfa: &Self::Template) -> ExportEntry {
        ExportEntry::with_addresses(
            Atom(mfa.module.atom_val() as u32),
            Atom(mfa.function.atom_val() as u32),
            mfa.arity as u32,
            export_trampoline(),
            crate::beam_jit_main::beam_save_calls_export(),
        )
    }

    fn finish_initialize(export: &ExportEntry) {
        export.initialize_shared_lambda();
    }

    // Port of export.c (export_stage), OTP-29.1.1.
    fn stage(export: &ExportEntry, active: usize, staging: usize) {
        export.stage(active, staging);
    }

    fn entry_bytes() -> Option<&'static AtomicUsize> {
        Some(&TOTAL_ENTRIES_BYTES)
    }
}

// Port of export.c (erts_find_export_entry, erts_export_get_or_make_stub, erts_export_put).
pub(crate) fn export_template((module, function, arity): Mfa) -> ErtsCodeMfa {
    ErtsCodeMfa {
        module: Term::atom(module),
        function: Term::atom(function),
        arity: arity as usize,
    }
}

/// `export_info(to, to_arg)`: `export_staged_info`.
// Port of erts/emulator/beam/export.c (export_info), OTP-29.1.1.
pub(crate) fn export_info(to: &mut impl std::io::Write) {
    table().info(to, crate::erl_crash_dump::erts_is_crash_dumping());
}

/// Persistent `export_tables` and `export_rwmutex`.
#[inline(always)]
pub(crate) fn table() -> &'static StagedTable<Export> {
    raw::table()
}

/// Initializes the per-code-index export tables and staged rwlock once during `erl_init`.
// Port of erts/emulator/beam/export.c:130-134 (init_export_table), OTP-29.1.1.
pub fn init_export_table() {
    raw::init();
}

/// Bytes occupied by export blobs (`export_entries_sz`).
pub(crate) fn export_entries_sz() -> usize {
    TOTAL_ENTRIES_BYTES.load(Ordering::Relaxed)
}

/// `erts_find_export_entry`: the export of `mfa` in the export table of `code_ix`.
///
/// Runs on a thread covered by the code indexes' thread progress (a scheduler).
// Port of erts/emulator/beam/export.c:154-169 (erts_find_export_entry), OTP-29.1.1.
#[inline(always)]
pub(crate) fn find_export_entry(mfa: &ErtsCodeMfa, code_ix: usize) -> Option<&'static ExportEntry> {
    raw::table().get(mfa, code_ix)
}

/// A loaded export or a function with a global export breakpoint.
// Port of erts/emulator/beam/export.c:181-195 (erts_find_function), OTP-29.1.1.
#[inline]
pub(crate) fn find_function(mfa: &ErtsCodeMfa, code_ix: usize) -> Option<&'static ExportEntry> {
    let export = find_export_entry(mfa, code_ix)?;
    (!is_export_trampoline_active(export, code_ix) || has_export_breakpoint(export))
        .then_some(export)
}

/// `erts_active_export_entry`: the export of `mfa` in the active export table.
// Port of erts/emulator/beam/export.h:175-181 (erts_active_export_entry), OTP-29.1.1.
#[unsafe(export_name = "erts_active_export_entry")]
pub(crate) extern "Rust" fn active_export_entry(mfa: Mfa) -> Option<&'static ExportEntry> {
    find_export_entry(&export_template(mfa), erts_active_code_ix())
}
const _: arinsal_external::ErtsActiveExportEntryFn = active_export_entry;
const _: arinsal_beamops::ErtsActiveExportEntryFn = active_export_entry;

/// Link-time table entry point called by term and ETF construction.
// Port of erts/emulator/beam/export.c:228-242 (erts_export_get_or_make_stub), OTP-29.1.1.
#[unsafe(no_mangle)]
pub extern "Rust" fn erts_export_get_or_make_stub(
    module: Atom,
    function: Atom,
    arity: u32,
) -> &'static ExportEntry {
    export_entry_or_stub(&export_template((module, function, arity)))
}
const _: arinsal_term::raw::ErtsExportGetOrMakeStubFn = erts_export_get_or_make_stub;

/// `erts_export_get_or_make_stub` in export.c.
// Port of erts/emulator/beam/export.c:228-242, OTP-29.1.1.
#[inline]
pub(crate) fn export_entry_or_stub(mfa: &ErtsCodeMfa) -> &'static ExportEntry {
    raw::table().upsert(mfa)
}

/// The exports a scheduler remembers for its dynamic calls.
const APPLIED_EXPORTS: usize = 1024;

/// The exports a scheduler applied last, by the hash of their MFA (docs/runtime/dynamic-apply.md).
///
/// Part of the scheduler's data and not of its thread-local storage: that lies on the thread's
/// stack, where `erts_get_stacklimit` leaves one page for it and the system
/// (ethread.c, ethr_thr_create).
///
/// Beyond erts: an export is never freed and keeps its MFA, and every code index calls through
/// the same one, so a remembered export needs no invalidation when code is loaded, purged or
/// traced.
pub(crate) struct AppliedExports([Cell<Option<&'static ExportEntry>>; APPLIED_EXPORTS]);

impl AppliedExports {
    pub(crate) fn new() -> Self {
        Self([const { Cell::new(None) }; APPLIED_EXPORTS])
    }

    /// The slot of `mfa`, as hash.h (hash_get_slot) maps a hash value.
    #[inline(always)]
    fn slot(&self, mfa: &ErtsCodeMfa) -> &Cell<Option<&'static ExportEntry>> {
        let hash = (mfa
            .module
            .tagged_word()
            .wrapping_mul(mfa.function.tagged_word()))
            ^ mfa.arity as u64;
        let bits = APPLIED_EXPORTS.ilog2();
        &self.0[(hash.wrapping_mul(11_400_714_819_323_198_485) >> (u64::BITS - bits)) as usize]
    }
}

/// The export of `mfa` when this scheduler applied it lately. The terms of `mfa` need not be
/// atoms: an export matches only its own two atoms.
#[inline(always)]
pub(crate) fn remembered_export(mfa: &ErtsCodeMfa) -> Option<&'static ExportEntry> {
    crate::erts_get_scheduler_data(|esdp| esdp.applied_exports.as_ref()?.slot(mfa).get())
        .flatten()
        .filter(|export| Export::matches(mfa, export))
}

/// `erts_export_get_or_make_stub` of `apply` and `fixed_apply`, remembered by this scheduler.
// Port of erts/emulator/beam/beam_common.c:1514-1520,1561 (apply, fixed_apply), OTP-29.1.1.
#[inline]
pub(crate) fn applied_export(mfa: &ErtsCodeMfa) -> &'static ExportEntry {
    remembered_export(mfa).unwrap_or_else(|| {
        let export = export_entry_or_stub(mfa);
        crate::erts_get_scheduler_data(|esdp| {
            if let Some(applied) = &esdp.applied_exports {
                applied.slot(mfa).set(Some(export));
            }
        });
        export
    })
}

/// The shared `beam_export_trampoline` every export enters while its trampoline is active.
#[inline(always)]
fn export_trampoline() -> usize {
    crate::beam_jit_main::beam_export_trampoline()
}

/// `erts_activate_export_trampoline`: code index `ix` of `ep` enters the export trampoline.
// Port of erts/emulator/beam/export.h:148-160, OTP-29.1.1.
#[inline(always)]
pub(crate) fn activate_export_trampoline(ep: &ExportEntry, ix: usize) {
    ep.set_address(ix, export_trampoline());
}

/// `erts_is_export_trampoline_active`.
// Port of erts/emulator/beam/export.h:162-172, OTP-29.1.1.
#[inline(always)]
pub(crate) fn is_export_trampoline_active(ep: &ExportEntry, ix: usize) -> bool {
    ep.address(ix) == export_trampoline()
}

/// Whether calls through `ep` hit a global call breakpoint (`op_i_generic_breakpoint` in its
/// trampoline).
#[inline(always)]
pub(crate) fn has_export_breakpoint(ep: &ExportEntry) -> bool {
    ep.trampoline_op() == OP_I_GENERIC_BREAKPOINT
}

/// Iterates the exports of `module` in the selected code index.
pub(crate) fn exports_of(
    module: Atom,
    ix: usize,
) -> impl DoubleEndedIterator<Item = &'static ExportEntry> {
    table()
        .objects(ix)
        .filter(move |export| export.module() == module)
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
pub(crate) fn delete_code(module: Atom, ix: usize) {
    for ep in exports_of(module, ix) {
        if is_export_trampoline_active(ep, ix) && has_export_breakpoint(ep) {
            ep.set_trampoline_op(TRAMPOLINE_NONE);
        }
        ep.set_bif_traced(false);
        ep.set_trampoline_op(OP_CALL_ERROR_HANDLER);
        ep.set_trampoline_address(0);
        activate_export_trampoline(ep, ix);
    }
}

/// `erts_export_put` on the staging export table: the export of `mfa`, made as a stub entering
/// the export trampoline when no code index has one yet.
// Port of erts/emulator/beam/export.c:204-226 (erts_export_put), OTP-29.1.1.
pub(crate) fn erts_export_put(mfa: Mfa) -> &'static ExportEntry {
    raw::table().put(&export_template(mfa))
}

/// `slot = erts_export_put(am_module, am_function, arity)` of a file's init function.
// Port of erts/emulator/beam/export.c:204-226 (erts_export_put), OTP-29.1.1.
pub(crate) fn export_put_into(slot: &ExportPtr, module: &str, function: &str, arity: u32) {
    let atoms = arinsal_term::global_atoms();
    let module = atoms.intern(module).expect("trap export module atom");
    let function = atoms.intern(function).expect("trap export function atom");
    slot.set(erts_export_put((module, function, arity)));
}

/// The export fix-up of erlang:finish_after_on_load/2. Kept code (`keep`, inside its staging
/// area `ix`) makes each deferred address callable and sends the module's other non-BIF
/// exports to the error handler; dropped code forgets the deferred addresses.
// Port of erts/emulator/beam/beam_bif_load.c:873-938 (erts_internal_finish_after_on_load_2),
// OTP-29.1.1.
pub(crate) fn finish_after_on_load(module: Atom, keep: bool, ix: usize) {
    for ep in exports_of(module, ix) {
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
/// `op_i_generic_breakpoint` and the address it continues with, not yet entered. False when the
/// trampoline is already active (the export is traced already).
// Port of erts/emulator/beam/erl_bif_trace.c:2692-2706 (erts_set_trace_pattern), OTP-29.1.1.
pub(crate) fn set_export_trace_breakpoint(ep: &ExportEntry) -> bool {
    let ix = erts_active_code_ix();
    if is_export_trampoline_active(ep, ix) {
        return false;
    }
    ep.set_trampoline_op(OP_I_GENERIC_BREAKPOINT);
    ep.set_trampoline_address(ep.address(ix));
    true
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
