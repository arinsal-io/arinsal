//! Port of erts/emulator/beam/atom.c, OTP-29.1.1.

use super::{AtomRec, AtomTable, AtomTemplate, MAX_ATOM_CHARACTERS, MAX_ATOM_SZ_FROM_LATIN1};
use crate::raw::rwmtx_data::RwMtxWriteGuard;
use std::mem::MaybeUninit;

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

// Port of erts/emulator/beam/atom.c:193 (latin1_to_utf8), OTP-29.1.1.
pub(super) fn latin1_to_utf8<'a>(
    source: &'a [u8],
    buffer: &'a mut [MaybeUninit<u8>; MAX_ATOM_SZ_FROM_LATIN1],
) -> &'a [u8] {
    debug_assert!(source.len() <= MAX_ATOM_CHARACTERS);
    let Some(first) = source.iter().position(|byte| byte & 0x80 != 0) else {
        return source;
    };
    buffer[..first].write_copy_of_slice(&source[..first]);
    let mut out = first;
    for &byte in &source[first..] {
        if byte & 0x80 == 0 {
            buffer[out].write(byte);
            out += 1;
        } else {
            buffer[out].write(0xc0 | (byte >> 6));
            buffer[out + 1].write(0x80 | (byte & 0x3f));
            out += 2;
        }
    }
    // SAFETY: the conversion initializes every byte in buffer[..out].
    unsafe { buffer[..out].assume_init_ref() }
}
