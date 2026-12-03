//! Static staged export storage. Port of erts/emulator/beam/erl_code_staged.h, OTP-29.1.1.

use std::cell::UnsafeCell;
use std::mem::MaybeUninit;
use std::sync::Once;

use arinsal_term::erl_code_staged::StagedTable;

use super::Export;

struct ExportTables(UnsafeCell<MaybeUninit<StagedTable<Export>>>);

// SAFETY: INIT publishes the table before the VM starts loading code or running schedulers.
// After initialization the storage is never reassigned, and StagedTable synchronizes mutations.
unsafe impl Sync for ExportTables {}

static INIT: Once = Once::new();
static EXPORT_TABLES: ExportTables = ExportTables(UnsafeCell::new(MaybeUninit::uninit()));

// Port of erl_code_staged.h (staged_init), OTP-29.1.1.
pub(super) fn init() {
    INIT.call_once(|| {
        // SAFETY: INIT serializes initialization and no runtime lookup starts before it completes.
        unsafe {
            EXPORT_TABLES
                .0
                .get()
                .write(MaybeUninit::new(StagedTable::new()))
        };
    });
}

#[inline(always)]
pub(super) fn table() -> &'static StagedTable<Export> {
    debug_assert!(INIT.is_completed());
    // SAFETY: code-index initialization completes INIT before readers reach the export table.
    // The standalone stub entry point also initializes it before accessing it.
    unsafe { (*EXPORT_TABLES.0.get()).assume_init_ref() }
}
