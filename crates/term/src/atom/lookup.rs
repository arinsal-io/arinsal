//! Finding an atom by its name. erts walks the chains of `erts_atom_table` under
//! `atom_read_lock` (atom.c, erts_atom_put_index and erts_atom_get); Arinsal keeps this second
//! index of the same atoms, which a managed thread reads without the lock
//! (docs/runtime/atom-lookup.md). `erts_atom_table` still decides which atoms exist: an atom
//! enters here with `atom_write_lock` held, right after `index_put`.

use std::cell::UnsafeCell;
use std::sync::atomic::{AtomicPtr, AtomicU64, Ordering};

use super::raw::Slots;
use super::{Atom, AtomRec};

/// Slots of the first vector: room for the atoms of a booted node.
const FIRST_SLOTS: usize = 1 << 15;

/// An open addressing table of `hash << 32 | index + 1`, 0 when empty, at most half full. The
/// low bits of `hash` choose the slot, so growing needs no name.
pub(super) struct AtomLookup {
    /// The current vector: its slot count less one, then the slots.
    vector: AtomicPtr<AtomicU64>,
    /// Changed only with `atom_write_lock` held.
    writer: UnsafeCell<Writer>,
}

/// What only the holder of `atom_write_lock` reaches.
pub(super) struct Writer {
    used: usize,
    /// Vectors that growth replaced. The `n`th waits in slot `n` until thread progress reaches
    /// its value; a 32-bit index allows fewer growths than there are slots.
    retired: [Option<(u64, Slots)>; u32::BITS as usize],
    grown: usize,
    pending: usize,
}

/// The first and last bytes of a name of at most 16 bytes, which with its length determine it.
#[inline(always)]
fn ends(name: &[u8]) -> (u64, u64) {
    let word = |at: &[u8]| u64::from_le_bytes(at.try_into().expect("eight bytes"));
    let half = |at: &[u8]| u64::from(u32::from_le_bytes(at.try_into().expect("four bytes")));
    let len = name.len();
    if len >= 8 {
        (word(&name[..8]), word(&name[len - 8..]))
    } else if len >= 4 {
        (half(&name[..4]), half(&name[len - 4..]))
    } else if len > 0 {
        let middle = u64::from(name[len / 2]) << 8;
        (u64::from(name[0]) | middle, u64::from(name[len - 1]))
    } else {
        (0, 0)
    }
}

/// Fold the 128-bit product of two words.
#[inline(always)]
#[expect(
    clippy::cast_possible_truncation,
    reason = "both halves of the product are kept"
)]
fn mix(a: u64, b: u64) -> u64 {
    let product = u128::from(a) * u128::from(b);
    product as u64 ^ (product >> 64) as u64
}

const K0: u64 = 0x9e37_79b9_7f4a_7c15;
const K1: u64 = 0xd1b5_4a32_d192_ed03;

/// The 32-bit hash of a name. It never leaves this module: `phash2`, ETS and the crash dump use
/// `atom_hash`.
#[inline(always)]
#[expect(clippy::cast_possible_truncation, reason = "the hash is the low half")]
fn hash(name: &[u8], (mut first, last): (u64, u64)) -> u32 {
    let mut seed = K0 ^ name.len() as u64;
    if let Some(tail) = name.len().checked_sub(16).filter(|&tail| tail > 0) {
        for chunk in name[..tail].chunks(16) {
            let (a, b) = ends(chunk);
            seed = mix(a ^ seed, b ^ K1);
        }
        (first, _) = ends(&name[tail..]);
    }
    mix(first ^ seed, last ^ K1) as u32
}

impl AtomLookup {
    /// An index of `atoms`, in index order.
    #[expect(
        clippy::cast_possible_truncation,
        reason = "the atom limit is below 2^32"
    )]
    pub(super) fn new<'a>(atoms: impl ExactSizeIterator<Item = &'a AtomRec>) -> Self {
        let slots = (2 * atoms.len() + 2).next_power_of_two().max(FIRST_SLOTS);
        let mut lookup = Self {
            vector: AtomicPtr::new(Slots::alloc(slots).into_ptr()),
            writer: UnsafeCell::new(Writer {
                used: 0,
                retired: [const { None }; u32::BITS as usize],
                grown: 0,
                pending: 0,
            }),
        };
        for (ix, rec) in atoms.enumerate() {
            let vector = lookup.vector.load(Ordering::Relaxed);
            lookup.writer.get_mut().insert(vector, rec, Atom(ix as u32));
        }
        lookup
    }

    /// The atom named `name`. `rec` maps an index stored here to its entry.
    ///
    /// The caller is a managed thread or holds `atom_table_lock`: either keeps the vector it
    /// loads here allocated until it returns.
    #[inline(always)]
    #[expect(
        clippy::cast_possible_truncation,
        reason = "the low half of a slot is the index plus one"
    )]
    pub(super) fn find<'a>(&self, name: &[u8], rec: impl Fn(Atom) -> &'a AtomRec) -> Option<Atom> {
        let slots = Slots::from_ptr(self.vector.load(Ordering::Acquire));
        let ends_of_name = ends(name);
        let hash = hash(name, ends_of_name);
        let mut at = hash as usize;
        loop {
            let slot = slots.at(at).load(Ordering::Acquire);
            if slot == 0 {
                return None;
            }
            if (slot >> 32) as u32 == hash {
                let atom = Atom(slot as u32 - 1);
                let other = rec(atom).name().as_bytes();
                if other.len() == name.len()
                    && ends(other) == ends_of_name
                    && (name.len() <= 16 || other == name)
                {
                    return Some(atom);
                }
            }
            at += 1;
        }
    }

    /// Add the atom that `index_put` just made; `writer` proves `atom_write_lock` is held.
    pub(super) fn add(&self, writer: &mut Writer, rec: &AtomRec, atom: Atom) {
        writer.release();
        let mut slots = Slots::from_ptr(self.vector.load(Ordering::Relaxed));
        if 2 * (writer.used + 1) > slots.len() {
            let grown = Slots::alloc(2 * slots.len());
            for at in 0..slots.len() {
                let slot = slots.at(at).load(Ordering::Relaxed);
                if slot != 0 {
                    grown.put(slot);
                }
            }
            let old = std::mem::replace(&mut slots, grown);
            self.vector.store(grown.into_ptr(), Ordering::Release);
            writer.retire(old);
        }
        writer.insert(slots.into_ptr(), rec, atom);
    }

    /// The writer's side.
    pub(super) fn writer(&self) -> *mut Writer {
        self.writer.get()
    }
}

impl Writer {
    fn insert(&mut self, vector: *mut AtomicU64, rec: &AtomRec, atom: Atom) {
        let name = rec.name().as_bytes();
        let hash = hash(name, ends(name));
        Slots::from_ptr(vector).put(u64::from(hash) << 32 | u64::from(atom.0 + 1));
        self.used += 1;
    }

    /// Keep `old`, which no new reader can reach.
    fn retire(&mut self, old: Slots) {
        self.retired[self.grown] = Some((arinsal_thr_progress::later_value(), old));
        self.grown += 1;
        self.pending += 1;
    }

    /// Free the vectors every managed thread has let go of.
    fn release(&mut self) {
        if self.pending == 0 {
            return;
        }
        for slot in &mut self.retired[..self.grown] {
            if let Some((_, old)) =
                slot.take_if(|(later, _)| arinsal_thr_progress::has_reached_value(*later))
            {
                old.free();
                self.pending -= 1;
            }
        }
    }
}

impl Slots {
    /// Store `slot` in the first empty place from its hash on. Readers may run: they see the
    /// slot empty or complete, and the entry it names was written before.
    fn put(self, slot: u64) {
        let mut at = (slot >> 32) as usize;
        while self.at(at).load(Ordering::Relaxed) != 0 {
            at += 1;
        }
        self.at(at).store(slot, Ordering::Release);
    }
}

#[cfg(test)]
mod tests {
    use super::{ends, hash};

    #[test]
    fn ends_tell_names_of_one_length_apart() {
        for len in 1..=16_usize {
            let name: Vec<u8> = (b'a'..).take(len).collect();
            for at in 0..len {
                let mut other = name.clone();
                other[at] = b'_';
                assert_ne!(ends(&name), ends(&other), "length {len}, byte {at}");
            }
        }
    }

    #[test]
    fn every_byte_of_a_long_name_reaches_the_hash() {
        for len in 17..=64_usize {
            let name: Vec<u8> = (b'A'..=b'Z').cycle().take(len).collect();
            let of = |name: &[u8]| hash(name, ends(name));
            for at in 0..len {
                let mut other = name.clone();
                other[at] = b'_';
                assert_ne!(of(&name), of(&other), "length {len}, byte {at}");
            }
        }
    }
}
