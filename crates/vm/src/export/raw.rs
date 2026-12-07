//! Static staged export storage. Port of erts/emulator/beam/erl_code_staged.h, OTP-29.1.1.

use std::cell::UnsafeCell;
use std::mem::MaybeUninit;

use arinsal_term::erl_code_staged::StagedTable;

use super::Export;

struct ExportTables(UnsafeCell<MaybeUninit<StagedTable<Export>>>);

// SAFETY: `init_export_table` writes `EXPORT_TABLES` once on the main thread during `erl_init`
// before any reader or scheduler thread starts. After initialization the storage is never
// reassigned, and `StagedTable` synchronizes mutations.
unsafe impl Sync for ExportTables {}

// Port of erts/emulator/beam/erl_code_staged.h (export_tables[ERTS_NUM_CODE_IX], export_rwmutex),
// OTP-29.1.1.
static EXPORT_TABLES: ExportTables = ExportTables(UnsafeCell::new(MaybeUninit::uninit()));

// Port of erts/emulator/beam/erl_code_staged.h (export_staged_init), OTP-29.1.1.
pub(super) fn init() {
    // SAFETY: `init_export_table` runs once during single-threaded `erl_init` before any reader
    // accesses `EXPORT_TABLES`.
    unsafe {
        EXPORT_TABLES
            .0
            .get()
            .write(MaybeUninit::new(StagedTable::new()));
    }
}

#[inline(always)]
pub(super) fn table() -> &'static StagedTable<Export> {
    // SAFETY: `init_export_table` initializes `EXPORT_TABLES` during `erl_init` before any
    // lookup or staging operation reaches the export table.
    unsafe { (*EXPORT_TABLES.0.get()).assume_init_ref() }
}
