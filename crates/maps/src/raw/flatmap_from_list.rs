//! Building a flatmap from a validated key/value list or pair array.
//!
//! Port of erts/emulator/beam/erl_map.c (`flatmap_from_validated_list`, `hashmap_from_validated_list`), OTP-29.1.1.

use super::{boxed, cons, read_word};
use crate::{MAP_HEADER_FLATMAP, is_atom_bits};
use arinsal_term::raw::{Cons, Tuple2, term_from_bits};
use arinsal_term::{HeapAlloc, Term};

/// Build a flatmap after the YCF helper validates the list.
///
/// # Safety
/// The live proper list has `allocated` elements. If `fill` is THE_NON_VALUE,
/// each element is a live two-tuple. The list and its elements stay live across HAlloc.
// Port of erts/emulator/beam/erl_map.c:367-472 (flatmap_from_validated_list), OTP-29.1.1.
#[inline(never)]
pub unsafe fn flatmap_from_validated_list<H: HeapAlloc + ?Sized>(
    mut list: Term,
    fill: Term,
    allocated: usize,
    heap: &mut H,
) -> Term {
    let pairs = std::iter::from_fn(|| {
        let cell = Cons::list_val(list)?;
        list = cell.tail();
        let item = cell.head();
        if fill.is_non_value() {
            // SAFETY: the YCF check validated every list element as a live two-tuple.
            Some(unsafe { Tuple2::from_validated(item) }.pair())
        } else {
            Some((item, fill))
        }
    });
    flatmap_from_validated_pairs(allocated, pairs, heap)
}

// Shared allocation and insertion walk of erl_map.c:375-472 (flatmap_from_validated_list).
#[inline]
pub(crate) fn flatmap_from_validated_pairs<H: HeapAlloc + ?Sized>(
    allocated: usize,
    pairs: impl Iterator<Item = (Term, Term)>,
    heap: &mut H,
) -> Term {
    if allocated == 0 {
        return crate::erts_empty_map();
    }

    let words = 3 + 1 + 2 * allocated;
    let ptr = heap.alloc_halloc(words);
    let tuple_arity = ptr;
    let ks = ptr.wrapping_add(1);
    let mp = ks.wrapping_add(allocated);
    let vs = mp.wrapping_add(3);
    // SAFETY: HAlloc reserved a key tuple at the start of the block.
    unsafe { tuple_arity.write((allocated as u64) << 6) };
    // SAFETY: the three-word map header follows the allocated key tuple.
    unsafe { mp.write(MAP_HEADER_FLATMAP) };
    // SAFETY: the map header includes its size word.
    unsafe { mp.wrapping_add(1).write(allocated as u64) };
    // SAFETY: the map header includes its key tuple word.
    unsafe { mp.wrapping_add(2).write(boxed(ptr).tagged_word()) };

    let mut pairs = pairs;
    let (key, value) = pairs
        .next()
        .expect("validated list length matches the iterator");
    // SAFETY: allocated is nonzero, so there is a first key slot.
    unsafe { ks.write(key.tagged_word()) };
    // SAFETY: allocated is nonzero, so there is a first value slot.
    unsafe { vs.write(value.tagged_word()) };
    let mut size = 1usize;
    let mut unused_size = 0usize;
    for (key, value) in pairs {
        let (idx, comparison) = if is_atom_bits(key.tagged_word()) {
            flatmap_insert_pos::<true, false>(ks, size, key)
        } else if key.tagged_word() & 1 != 0 {
            flatmap_insert_pos::<false, false>(ks, size, key)
        } else {
            flatmap_insert_pos::<false, true>(ks, size, key)
        };
        if comparison == 0 {
            // SAFETY: the search located an existing key slot at idx - 1.
            unsafe { ks.wrapping_add(idx - 1).write(key.tagged_word()) };
            // SAFETY: the corresponding value slot is initialized and writable.
            unsafe { vs.wrapping_add(idx - 1).write(value.tagged_word()) };
            unused_size += 1;
        } else {
            let mut i = size;
            while i > idx {
                // SAFETY: there is room for this insertion, and i - 1 is initialized.
                unsafe { ks.wrapping_add(i).write(read_word(ks, i - 1)) };
                // SAFETY: the matching value array has the same capacity and prefix.
                unsafe { vs.wrapping_add(i).write(read_word(vs, i - 1)) };
                i -= 1;
            }
            // SAFETY: the shift left a free in-bounds key slot at idx.
            unsafe { ks.wrapping_add(idx).write(key.tagged_word()) };
            // SAFETY: the shift also left its corresponding value slot free.
            unsafe { vs.wrapping_add(idx).write(value.tagged_word()) };
            size += 1;
        }
    }

    if unused_size > 0 {
        // SAFETY: unused_size is nonzero, so the reserved key tuple has a spare word.
        unsafe {
            ks.wrapping_add(size)
                .write(((unused_size as u64 - 1) << 6) | 0x08)
        };
        heap.hrelease(vs.wrapping_add(size + unused_size), vs.wrapping_add(size));
    }
    // SAFETY: the key tuple's arity word remains inside the retained block.
    unsafe { tuple_arity.write((size as u64) << 6) };
    // SAFETY: releasing unused values leaves the map's size word intact.
    unsafe { mp.wrapping_add(1).write(size as u64) };
    boxed(mp)
}

// Port of erts/emulator/beam/erl_map.c:426-435 (flatmap_from_validated_list), OTP-29.1.1.
// The compiled erts loop selects the atom and non-boxed cases once per incoming key.
#[inline(always)]
fn flatmap_insert_pos<const IS_ATOM: bool, const MAY_BE_FLOAT: bool>(
    keys: *const u64,
    mut idx: usize,
    key: Term,
) -> (usize, isize) {
    loop {
        let previous = term_from_bits(read_word(keys, idx - 1));
        let both_atoms = IS_ATOM && is_atom_bits(previous.tagged_word());
        let comparison =
            arinsal_term::erts_cmp_flatmap_keys::<MAY_BE_FLOAT>(key, previous, both_atoms);
        if comparison >= 0 {
            return (idx, comparison);
        }
        idx -= 1;
        if idx == 0 {
            return (idx, comparison);
        }
    }
}

/// The `Eterm *hp` and `Eterm res` locals of an erts cons-building loop over one
/// `HAlloc(2 * cells)` block.
///
/// Port of the `hp = HAlloc(p, 2 * n); … res = CONS(hp, value, res); hp += 2;` loops in
/// erts/emulator/beam/erl_map.c (maps_keys_1_helper, hashmap_keys, hashmap_values,
/// hashmap_from_validated_list), OTP-29.1.1. It outlives one call only as a YCF local of a
/// yielded BIF, whose process has GC disabled meanwhile, so `hp` stays valid.
pub struct ConsCursor {
    hp: usize,
    res: Term,
}

impl ConsCursor {
    /// `hp = HAlloc(p, 2 * cells); res = NIL;`.
    #[inline(always)]
    pub fn halloc<H: HeapAlloc + ?Sized>(heap: &mut H, cells: usize) -> Self {
        Self {
            hp: heap.alloc_halloc(2 * cells) as usize,
            res: Term::NIL,
        }
    }

    /// `res = CONS(hp, head, res); hp += 2;`.
    #[inline(always)]
    pub fn cons(&mut self, head: Term) {
        self.res = self.cell(head, self.res);
    }

    /// `CONS(hp, head, tail); hp += 2;` as an independent cell, e.g. a HAMT leaf `[Key | Value]`.
    #[inline(always)]
    pub fn cell(&mut self, head: Term, tail: Term) -> Term {
        let hp = self.hp as *mut u64;
        // SAFETY: callers write at most cells cells from the HAlloc(2 * cells) block.
        unsafe { hp.write(head.tagged_word()) };
        // SAFETY: the next word belongs to the same reserved cell.
        unsafe { hp.wrapping_add(1).write(tail.tagged_word()) };
        self.hp += 2 * std::mem::size_of::<u64>();
        cons(hp)
    }

    /// The list built so far (`res`).
    #[inline(always)]
    pub fn res(&self) -> Term {
        self.res
    }
}
