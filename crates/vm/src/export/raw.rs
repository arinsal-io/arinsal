//! Static staged export storage. Port of erts/emulator/beam/erl_code_staged.h, OTP-29.1.1.

use arinsal_term::erl_code_staged::{StagedTable, StagedTableStatic};
use arinsal_thr_progress::erts_cache_aligned;

use super::Export;
use arinsal_term::ExportEntry;

// Port of erts/emulator/beam/erl_code_staged.h (export_tables[ERTS_NUM_CODE_IX], export_rwmutex),
// OTP-29.1.1.
erts_cache_aligned! {
    static EXPORT_TABLES: StagedTableStatic<Export> = StagedTableStatic::new();
}

// Port of erts/emulator/beam/erl_code_staged.h (export_staged_init), OTP-29.1.1.
pub(super) fn init() {
    EXPORT_TABLES.init();
}

#[inline(always)]
pub(super) fn table() -> &'static StagedTable<Export> {
    EXPORT_TABLES.get()
}

/// `static Export *x_trap`: set once by `erts_export_put` in the owning file's init function
/// (`erl_init`, single-threaded, before any scheduler thread starts) and read as a plain pointer.
// Port of erts/emulator/beam/export.h (Export *), OTP-29.1.1.
pub(crate) struct ExportPtr(std::sync::atomic::AtomicPtr<ExportEntry>);

impl ExportPtr {
    pub(crate) const fn new() -> Self {
        Self(std::sync::atomic::AtomicPtr::new(std::ptr::null_mut()))
    }

    /// `x_trap = erts_export_put(...)`.
    pub(crate) fn set(&self, ep: &'static ExportEntry) {
        self.0.store(
            std::ptr::from_ref(ep).cast_mut(),
            std::sync::atomic::Ordering::Relaxed,
        );
    }

    /// The export the init function stored.
    #[inline(always)]
    pub(crate) fn get(&self) -> &'static ExportEntry {
        let ep = self.0.load(std::sync::atomic::Ordering::Relaxed);
        debug_assert!(!ep.is_null(), "trap export read before its init function");
        // SAFETY: `set` stored a `&'static ExportEntry` from the export table during `erl_init`,
        // before any reader runs; entries are never freed.
        unsafe { &*ep }
    }
}
