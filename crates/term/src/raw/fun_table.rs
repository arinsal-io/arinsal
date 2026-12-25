//! Fun and export entries as the term layer meets them: stub links into the staged tables, loader literal funs and static exports.
//!
//! Port of erts/emulator/beam/erl_fun.c, export.c and external.c (stub lookups) and of jit/asm_load.c
//! and generators.tab (`MakeLiteralFun`), OTP-29.1.1.

use super::{load_at, store_at};
use crate::{HeapAlloc, Term};
use std::cell::UnsafeCell;
use std::mem::MaybeUninit;

// The VM owns the staged tables. Term construction crosses this link-time boundary just as
// erts' external.c calls the fun/export table functions directly.
// `safe`: a call's only precondition is that the definition has this signature, which the
// `const _` checks below and at each definition make the compiler enforce.
unsafe extern "Rust" {
    safe fn erts_fun_entry_get_or_make_stub(
        candidate: &crate::FunEntry,
    ) -> &'static crate::FunEntry;
    safe fn erts_export_get_or_make_stub(
        module: crate::Atom,
        function: crate::Atom,
        arity: u32,
    ) -> &'static crate::ExportEntry;
}

/// Signature of `erts_fun_entry_get_or_make_stub`.
pub type ErtsFunEntryGetOrMakeStubFn = fn(&crate::FunEntry) -> &'static crate::FunEntry;

/// Signature of `erts_export_get_or_make_stub`.
pub type ErtsExportGetOrMakeStubFn =
    fn(crate::Atom, crate::Atom, u32) -> &'static crate::ExportEntry;

const _: ErtsFunEntryGetOrMakeStubFn = erts_fun_entry_get_or_make_stub;

const _: ErtsExportGetOrMakeStubFn = erts_export_get_or_make_stub;

/// Calls the runtime's staged local-fun table.
pub(crate) fn fun_entry_get_or_make_stub(candidate: &crate::FunEntry) -> &'static crate::FunEntry {
    erts_fun_entry_get_or_make_stub(candidate)
}

/// Allocates the word for a zero-capture `ErlFunThing` before the loader publishes it.
/// The returned word may only be emitted as a code operand until its entry is bound.
// Port of erts/emulator/beam/generators.tab (MakeLiteralFun), OTP-29.1.1.
pub fn unbound_lambda_literal(heap: &mut crate::VecHeap, arity: u8) -> u64 {
    let header = crate::fun::local_fun_header(arity, 0);
    let words = heap.alloc_halloc(2);
    store_at(words, header);
    store_at(words.wrapping_add(1), 0);
    Term::from_ptr(words, 2).tagged_word()
}

/// Puts the canonical entry into a loader-owned zero-capture literal.
///
/// # Safety
///
/// `literal` must come from `unbound_lambda_literal`, in a live literal heap
/// inaccessible to running code. The fun table must retain `entry`.
// Port of erts/emulator/beam/jit/asm_load.c:1225-1237, OTP-29.1.1.
pub unsafe fn bind_lambda_literal(literal: u64, entry: &crate::FunEntry) {
    let words = (literal & !7) as *mut u64;
    let slot = words.wrapping_add(1);
    assert_eq!(load_at(slot), 0);
    store_at(slot, std::ptr::from_ref(entry) as u64);
}

/// Calls the runtime's code-indexed export table.
pub(crate) fn export_get_or_make_stub(
    module: crate::Atom,
    function: crate::Atom,
    arity: u32,
) -> &'static crate::ExportEntry {
    erts_export_get_or_make_stub(module, function, arity)
}

/// `static Export x_trap_export` / `Export bif_trap_exports__[i]`: an export struct that erts
/// fills in place once during `erl_init` (`erts_init_trap_export`, `init_emulator`) and reads
/// directly afterwards.
// Port of erts/emulator/beam/export.h (Export), bif.c (erts_init_trap_export) and
// erl_bif_table.c (bif_trap_exports__), OTP-29.1.1.
pub struct ExportStatic(UnsafeCell<MaybeUninit<crate::ExportEntry>>);

// SAFETY: `init` writes the storage once on the main thread during `erl_init` before any reader
// or scheduler thread starts; afterwards it is only read, and `ExportEntry` mutates through
// atomics.
unsafe impl Sync for ExportStatic {}

impl ExportStatic {
    /// Zero-state storage, as a C static.
    pub const fn new() -> Self {
        Self(UnsafeCell::new(MaybeUninit::uninit()))
    }

    /// Fill the struct in place.
    pub fn init(&self, export: crate::ExportEntry) {
        // SAFETY: the single init call precedes every reader (see the `Sync` impl).
        unsafe { self.0.get().write(MaybeUninit::new(export)) };
    }

    /// The initialized export.
    #[inline(always)]
    pub fn get(&self) -> &crate::ExportEntry {
        // SAFETY: `init` initialized the ExportEntry in place before any reader.
        unsafe { &*self.0.get().cast::<crate::ExportEntry>() }
    }
}

impl Default for ExportStatic {
    fn default() -> Self {
        Self::new()
    }
}
