//! Storage of the process-wide atom table (`erts_atom_table`) and its lock (`atom_table_lock`).
// Port of erts/emulator/beam/atom.c (`IndexTable erts_atom_table`, `static erts_rwmtx_t
// atom_table_lock`, init_atom_table), OTP-29.1.1.

use arinsal_thr_progress::erts_cache_aligned;
use std::cell::UnsafeCell;
use std::mem::MaybeUninit;
use std::sync::Once;

use crate::atom::AtomTable;
use crate::raw::rwmtx_data::RwMtxData;
use arinsal_thr_progress::InitOnceStatic;

struct GlobalAtomTable(UnsafeCell<MaybeUninit<AtomTable>>);

// SAFETY: the table is written once inside `INIT.call_once` before any reader runs (erl_init order:
// init_atom_table before anything reads atoms), and `AtomTable` itself is `Sync`.
unsafe impl Sync for GlobalAtomTable {}

erts_cache_aligned! {
    static ERTS_ATOM_TABLE: GlobalAtomTable =
        GlobalAtomTable(UnsafeCell::new(MaybeUninit::uninit()));
}
static INIT: Once = Once::new();

erts_cache_aligned! {
    static ATOM_TABLE_LOCK: InitOnceStatic<RwMtxData<()>> = InitOnceStatic::new();
}

/// `init_atom_table`: `erts_rwmtx_init_opt(&atom_table_lock, ...)`, then the table, once; later
/// calls (more VM boots or tests in one OS process) are no-ops.
pub(crate) fn init(make: impl FnOnce() -> AtomTable) {
    INIT.call_once(|| {
        ATOM_TABLE_LOCK.init(RwMtxData::new(()));
        let table = make();
        // SAFETY: `call_once` makes this the single writer, before any reader.
        unsafe { (*ERTS_ATOM_TABLE.0.get()).write(table) };
    });
}

/// `erts_atom_table`, read without an init check as erts does.
#[inline(always)]
pub(crate) fn get() -> &'static AtomTable {
    debug_assert!(
        INIT.is_completed(),
        "init_atom_table() must run before global_atoms()"
    );
    // SAFETY: the cell is never written again after readers enter.
    let table = unsafe { &*ERTS_ATOM_TABLE.0.get() };
    // SAFETY: init_atom_table completed before the reader reached the table.
    unsafe { table.assume_init_ref() }
}

/// `atom_table_lock`, read without an init check as erts does.
#[inline(always)]
pub(crate) fn atom_table_lock() -> &'static RwMtxData<()> {
    debug_assert!(
        INIT.is_completed(),
        "init_atom_table() must run before atom_table_lock"
    );
    ATOM_TABLE_LOCK.get()
}
