//! Storage of the process-wide atom table (`erts_atom_table`).
// Port of erts/emulator/beam/atom.c (`static IndexTable erts_atom_table`, init_atom_table), OTP-29.1.1.

use std::cell::UnsafeCell;
use std::mem::MaybeUninit;
use std::sync::Once;

use crate::atom::AtomTable;

struct GlobalAtomTable(UnsafeCell<MaybeUninit<AtomTable>>);

// SAFETY: the table is written once inside `INIT.call_once` before any reader runs (erl_init order:
// init_atom_table before anything reads atoms), and `AtomTable` itself is `Sync`.
unsafe impl Sync for GlobalAtomTable {}

static ERTS_ATOM_TABLE: GlobalAtomTable = GlobalAtomTable(UnsafeCell::new(MaybeUninit::uninit()));
static INIT: Once = Once::new();

/// `init_atom_table`: store the table once; later calls (more VM boots or tests in one OS process) are no-ops.
pub(crate) fn init(make: impl FnOnce() -> AtomTable) {
    INIT.call_once(|| {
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
