//! Port of erts/emulator/beam/atom.c, OTP-29.1.1.

use super::{AtomRec, AtomTable, AtomTemplate};
use crate::raw::rwmtx_data::RwMtxWriteGuard;

// SAFETY: `erts_atom_table`'s hash is reached only under `atom_table_lock` (read side for
// lookups, write side for `index_put`), or by the crash dumper while every other thread is
// suspended; its index pages and `entries` are atomics read without the lock, as in atom.c.
unsafe impl Sync for AtomTable {}

impl AtomTable {
    /// `index_put(&erts_atom_table, tmpl)` with `atom_write_lock` held.
    // Port of erts/emulator/beam/atom.c (erts_atom_put_index: index_put_entry), OTP-29.1.1.
    pub(super) fn index_put_locked(
        &self,
        _lock: &RwMtxWriteGuard<'static, ()>,
        tmpl: &AtomTemplate<'_>,
    ) -> &AtomRec {
        // SAFETY: the write side of `atom_table_lock` excludes every other reader and writer
        // of the hash.
        unsafe { self.index.put_entry_shared(tmpl) }
    }

    /// `index_erase_latest_from(&erts_atom_table, from_ix)` with `atom_write_lock` held.
    pub(super) fn erase_latest_from_locked(
        &self,
        _lock: &RwMtxWriteGuard<'static, ()>,
        from_ix: usize,
    ) {
        // SAFETY: as for `index_put_locked`.
        unsafe { self.index.erase_latest_from_shared(from_ix) }
    }
}

impl AtomRec {
    // Port of erts/emulator/beam/atom.c (erts_atom_get_name), OTP-29.1.1.
    #[inline(always)]
    pub(super) fn name(&self) -> &str {
        let bytes = crate::raw::atom_literal_bytes(self.bin, self.len as usize);
        // SAFETY: atom_alloc stores only validated UTF-8 in the immutable literal binary.
        unsafe { std::str::from_utf8_unchecked(bytes) }
    }
}
