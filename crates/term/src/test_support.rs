//! Test table entry points for term-only test binaries.
//!
//! The VM supplies these symbols in a runtime. Term tests use one process-local table per test
//! binary, matching the stable table ownership needed by terms without adding a production
//! fallback.
use crate::{Atom, ExportEntry, FunEntry};
use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};

type FunKey = (Atom, u32, u8, [u8; 16]);
type ExportKey = (Atom, Atom, u32);

static FUN_TABLE: OnceLock<Mutex<HashMap<FunKey, Arc<FunEntry>>>> = OnceLock::new();
static EXPORT_TABLE: OnceLock<Mutex<HashMap<ExportKey, Arc<ExportEntry>>>> = OnceLock::new();

/// Test double for `erl_fun.c`'s `erts_fun_entry_get_or_make_stub`.
#[unsafe(no_mangle)]
pub extern "Rust" fn erts_fun_entry_get_or_make_stub(candidate: Arc<FunEntry>) -> Arc<FunEntry> {
    let key = (
        candidate.module,
        candidate.index,
        candidate.arity,
        candidate.uniq,
    );
    Arc::clone(
        FUN_TABLE
            .get_or_init(Default::default)
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .entry(key)
            .or_insert(candidate),
    )
}

/// Test double for `export.c`'s `erts_export_get_or_make_stub`.
#[unsafe(no_mangle)]
pub extern "Rust" fn erts_export_get_or_make_stub(
    module: Atom,
    function: Atom,
    arity: u32,
) -> Arc<ExportEntry> {
    Arc::clone(
        EXPORT_TABLE
            .get_or_init(Default::default)
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .entry((module, function, arity))
            .or_insert_with(|| Arc::new(ExportEntry::new(module, function, arity))),
    )
}
