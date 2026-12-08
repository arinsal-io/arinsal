//! Link symbols for binaries that use `arinsal_term` without the VM (crate tests, examples),
//! including the no-scheduler erts functions of `arinsal_erts_process`.
//! The VM defines these in erl_fun.c / export.c / erl_hl_timer.c / erl_node_tables.c ports;
//! a test binary links this crate instead (`use arinsal_term_test_symbols as _;`).

use arinsal_term::{Atom, ExportEntry, FunEntry};
use std::collections::HashMap;
use std::ffi::c_void;
use std::sync::{Mutex, OnceLock};

arinsal_erts_process::vm_less_scheduler_symbols!();

type FunKey = (Atom, u32, u8, [u8; 16]);
type ExportKey = (Atom, Atom, u32);

static FUN_TABLE: OnceLock<Mutex<HashMap<FunKey, &'static FunEntry>>> = OnceLock::new();
static EXPORT_TABLE: OnceLock<Mutex<HashMap<ExportKey, &'static ExportEntry>>> = OnceLock::new();

/// Test export table lookup used by safe external term decoding.
#[unsafe(no_mangle)]
pub extern "Rust" fn erts_active_export_entry(mfa: ExportKey) -> Option<&'static ExportEntry> {
    EXPORT_TABLE.get()?.lock().ok()?.get(&mfa).copied()
}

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

static TEST_DIST_ENTRY: u8 = 0;

#[unsafe(no_mangle)]
pub extern "Rust" fn erts_start_timer_callback(timeout_ms: u64, callback: fn(usize), arg: usize) {
    std::thread::spawn(move || {
        if timeout_ms != 0 {
            std::thread::sleep(std::time::Duration::from_millis(timeout_ms));
        }
        callback(arg)
    });
}

#[unsafe(no_mangle)]
pub extern "Rust" fn erts_find_or_insert_dist_entry(_sysname: u64) -> *mut c_void {
    std::ptr::addr_of!(TEST_DIST_ENTRY).cast_mut().cast()
}

#[unsafe(no_mangle)]
pub extern "Rust" fn erts_deref_dist_entry(_dep: *mut c_void) {}

#[unsafe(no_mangle)]
pub extern "Rust" fn erts_ref_dist_entry(_dep: *mut c_void) {}
