//! Test counterparts to erl_fun.c and export.c table entry points for term library unit tests.

use crate::{Atom, ExportEntry, FunEntry};
use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};

type FunKey = (Atom, u32, u8, [u8; 16]);
type ExportKey = (Atom, Atom, u32);

static FUN_TABLE: OnceLock<Mutex<HashMap<FunKey, &'static FunEntry>>> = OnceLock::new();
static EXPORT_TABLE: OnceLock<Mutex<HashMap<ExportKey, &'static ExportEntry>>> = OnceLock::new();

/// Test double for `erl_fun.c`'s `erts_fun_entry_get_or_make_stub`.
#[unsafe(no_mangle)]
pub extern "Rust" fn erts_fun_entry_get_or_make_stub(candidate: &FunEntry) -> &'static FunEntry {
    let key = (
        candidate.module,
        candidate.index,
        candidate.arity,
        candidate.uniq,
    );
    FUN_TABLE
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .entry(key)
        .or_insert_with(|| Box::leak(Box::new(candidate.clone())))
}

/// Test double for `export.c`'s `erts_export_get_or_make_stub`.
#[unsafe(no_mangle)]
pub extern "Rust" fn erts_export_get_or_make_stub(
    module: Atom,
    function: Atom,
    arity: u32,
) -> &'static ExportEntry {
    let mut exports = EXPORT_TABLE
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    exports.entry((module, function, arity)).or_insert_with(|| {
        let export = Box::leak(Box::new(ExportEntry::new(module, function, arity)));
        export.initialize_shared_lambda();
        export
    })
}
