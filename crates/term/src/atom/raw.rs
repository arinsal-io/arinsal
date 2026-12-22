//! Port of erts/emulator/beam/atom.c, OTP-29.1.1.

use super::{Atom, AtomRec, AtomTable, AtomTemplate, MAX_ATOM_CHARACTERS, MAX_ATOM_SZ_FROM_LATIN1};
use crate::raw::rwmtx_data::RwMtxWriteGuard;
use arinsal_alloc::typed::{ErtsAlcType, erts_alloc, erts_free};
use std::mem::MaybeUninit;
use std::ptr::NonNull;
use std::sync::atomic::AtomicU64;

// SAFETY: `erts_atom_table`'s hash is reached only under `atom_table_lock` (read side for
// lookups, write side for `index_put`), or by the crash dumper while every other thread is
// suspended; its index pages and `entries` are atomics read without the lock, as in atom.c.
// `lookup` is read through atomics and written with the write side of the lock held.
unsafe impl Sync for AtomTable {}

impl AtomTable {
    /// `index_put(&erts_atom_table, tmpl)` with `atom_write_lock` held.
    // Port of erts/emulator/beam/atom.c (erts_atom_put_index: index_put_entry), OTP-29.1.1.
    pub(super) fn index_put_locked(
        &self,
        _lock: &RwMtxWriteGuard<'static, ()>,
        tmpl: &AtomTemplate<'_>,
    ) -> &AtomRec {
        let known = self.index.num_entries();
        // SAFETY: the write side of `atom_table_lock` excludes every other reader and writer
        // of the hash.
        let rec = unsafe { self.index.put_entry_shared(tmpl) };
        if self.index.num_entries() != known {
            // SAFETY: the writer's state is reached only here, with the write side of the lock
            // held.
            let writer = unsafe { &mut *self.lookup.writer() };
            self.lookup.add(writer, rec, Atom(known as u32));
        }
        rec
    }
}

/// A vector of [`super::lookup::AtomLookup`]: the slot count less one, then the slots. Its
/// owner frees it after the last reader; the count is a power of two and never changes.
#[derive(Clone, Copy)]
pub(super) struct Slots(NonNull<AtomicU64>);

impl Slots {
    /// `len` empty slots; `len` is a power of two.
    pub(super) fn alloc(len: usize) -> Self {
        debug_assert!(len.is_power_of_two());
        let block = erts_alloc(ErtsAlcType::ATOM_TABLE, (len + 1) * size_of::<u64>()).cast::<u64>();
        // SAFETY: the block is fresh, word aligned and holds `len + 1` words.
        unsafe { block.write_bytes(0, len + 1) };
        // SAFETY: as above.
        unsafe { block.write(len as u64 - 1) };
        Self(block.cast())
    }

    pub(super) fn from_ptr(vector: *mut AtomicU64) -> Self {
        Self(NonNull::new(vector).expect("the lookup always has a vector"))
    }

    pub(super) fn into_ptr(self) -> *mut AtomicU64 {
        self.0.as_ptr()
    }

    pub(super) fn len(self) -> usize {
        self.mask() + 1
    }

    #[inline(always)]
    #[expect(
        clippy::cast_possible_truncation,
        reason = "the word holds a `usize` count"
    )]
    fn mask(self) -> usize {
        // SAFETY: the vector is live and `alloc` wrote its first word before publication.
        unsafe { self.0.cast::<u64>().read() as usize }
    }

    /// Slot `at`, modulo the slot count.
    #[inline(always)]
    pub(super) fn at<'a>(self, at: usize) -> &'a AtomicU64 {
        // SAFETY: the mask keeps the slot inside the vector.
        let slot = unsafe { self.0.add(1 + (at & self.mask())) };
        // SAFETY: the vector is live, as the callers in `lookup` establish.
        unsafe { slot.as_ref() }
    }

    /// `erts_free`; no reader is left.
    pub(super) fn free(self) {
        erts_free(ErtsAlcType::ATOM_TABLE, self.0.cast());
    }
}

// SAFETY: a vector may be freed by any thread, as `erts_free` allows; its slots are atomics.
unsafe impl Send for Slots {}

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
