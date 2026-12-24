//! Distribution atom tables: the per-connection [`AtomCache`] and the per-message
//! [`AtomTranslationTable`].
//!
//! Port of the atom cache map of erts/emulator/beam/external.c (`ErtsAtomCacheMap`,
//! `ErtsAtomTranslationTable`), OTP-29.1.1.

use crate::error::{DecodeError, invalid};

/// OTP distribution atom cache, with 8 segments of 256 entries each.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AtomCache {
    pub(super) entries: Vec<Option<CacheAtom>>,
    next_slot: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum CacheAtom {
    Text(String),
    Indexed(u32),
}

pub(super) type AtomIndexFn<'a> = &'a dyn Fn(&str) -> Option<u32>;
pub(super) type AtomNameFn<'a> = &'a dyn Fn(u32) -> Option<String>;
pub(super) type AtomCallbacks<'a> = (AtomIndexFn<'a>, AtomNameFn<'a>);

impl Default for AtomCache {
    fn default() -> Self {
        Self {
            entries: vec![None; 2048],
            next_slot: 0,
        }
    }
}

impl AtomCache {
    /// Create an empty per-connection cache.
    pub fn new() -> Self {
        Self::default()
    }

    /// Read one cache slot by its 11-bit index.
    pub fn get(&self, slot: usize) -> Option<&str> {
        self.entries
            .get(slot)
            .and_then(Option::as_ref)
            .and_then(|atom| match atom {
                CacheAtom::Text(text) => Some(text.as_str()),
                CacheAtom::Indexed(_) => None,
            })
    }

    /// Replace one cache slot by its 11-bit index.
    pub fn set(&mut self, slot: usize, atom: impl Into<String>) -> Result<(), DecodeError> {
        let entry = self
            .entries
            .get_mut(slot)
            .ok_or_else(|| invalid(0, "atom cache slot out of range"))?;
        *entry = Some(CacheAtom::Text(atom.into()));
        Ok(())
    }

    pub(super) fn allocate(&mut self, atom: &str) -> (usize, bool) {
        if let Some(slot) = self.entries.iter().position(|entry| {
            entry.as_ref().is_some_and(|entry| match entry {
                CacheAtom::Text(text) => text == atom,
                CacheAtom::Indexed(_) => false,
            })
        }) {
            return (slot, false);
        }
        let slot = self.next_slot;
        self.next_slot = (self.next_slot + 1) % self.entries.len();
        self.entries[slot] = Some(CacheAtom::Text(atom.to_owned()));
        (slot, true)
    }

    pub(super) fn set_indexed(&mut self, slot: usize, index: u32) {
        self.entries[slot] = Some(CacheAtom::Indexed(index));
    }

    pub(super) fn get_indexed(&self, slot: usize) -> Option<u32> {
        match self.entries.get(slot)?.as_ref()? {
            CacheAtom::Indexed(index) => Some(*index),
            CacheAtom::Text(_) => None,
        }
    }
}

/// Per-message mapping from `ATOM_CACHE_REF` indexes to decoded atoms.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AtomTranslationTable {
    pub(super) atoms: Vec<String>,
    /// The runtime atom index of each entry (`ErtsAtomTranslationTable.atom`), filled by
    /// [`decode_dist_packet_indexed`] only.
    pub(super) indices: Vec<u32>,
}

impl AtomTranslationTable {
    /// `attab.atom[0..attab.size]`: the runtime atom indices, empty unless the packet was
    /// decoded by [`decode_dist_packet_indexed`].
    pub fn atom_indices(&self) -> &[u32] {
        &self.indices
    }

    /// Return an atom by its message-local reference index.
    pub fn get(&self, index: usize) -> Option<&str> {
        self.atoms.get(index).map(String::as_str)
    }

    /// Number of message-local references.
    pub fn len(&self) -> usize {
        self.atoms.len()
    }

    /// Whether the table has no entries.
    pub fn is_empty(&self) -> bool {
        self.atoms.is_empty()
    }
}
