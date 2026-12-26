//! The `MapRef` view of a flatmap and the flatmap key-order helpers.
//!
//! Port of erts/emulator/beam/erl_map.c (`flatmap_t`, `erts_validate_and_sort_flatmap`, `erts_usort_flatmap`), OTP-29.1.1.

use super::boxed::{boxed_header, boxed_word, boxed_words_at};
use super::{WrongShape, load_at, store_at, write_tagged};
use crate::{ARITY, POS_BIG, Term};

/// Sorts evaluated flatmap keys and their values in place, keeping the last duplicate.
///
/// The map must belong to the current exclusive heap allocation, as in `matchMkFlatMap`
/// immediately before OTP calls `erts_usort_flatmap`, and its key tuple as well unless its keys
/// are in order: nothing is written then, so many maps and schedulers can share such a tuple.
// Port of erts/emulator/beam/erl_map.c:3218-3252 (erts_usort_flatmap), OTP-29.1.1.
pub fn usort_flatmap_in_place(map: Term) {
    // SAFETY: the caller passes a newly allocated flatmap and its owned key tuple; the heap
    // remains exclusive while the match-spec instruction builds and normalizes the map.
    let map_ptr = unsafe { map.raw_ptr() }.cast_mut();
    let mut size = usize::try_from(load_at(map_ptr.wrapping_add(1))).unwrap();
    let keys_term = Term(load_at(map_ptr.wrapping_add(2)));
    // SAFETY: the map's key term points into the same exclusive allocation.
    let keys_ptr = unsafe { keys_term.raw_ptr() }.cast_mut();
    let keys = keys_ptr.wrapping_add(1);
    let values = map_ptr.wrapping_add(3);
    let built = size;
    let mut ix = 1;
    while ix < size {
        let mut jx = ix;
        while jx > 0 {
            let key = keys.wrapping_add(jx);
            let previous_key = keys.wrapping_add(jx - 1);
            let ordering = crate::flat_key_cmp(Term(load_at(key)), Term(load_at(previous_key)));
            if ordering > 0 {
                break;
            }
            let value = values.wrapping_add(jx);
            let previous_value = values.wrapping_add(jx - 1);
            if ordering == 0 {
                // OTP moves `size - ix` words. With the equal key further down that is too few: erl
                // 29.1.1 then returns a map that has one key twice and has lost another.
                // SAFETY: both possibly overlapping ranges lie in the exclusive key tuple.
                unsafe { std::ptr::copy(key, previous_key, size - jx) };
                // SAFETY: both possibly overlapping ranges lie in the exclusive values array.
                unsafe { std::ptr::copy(value, previous_value, size - jx) };
                size -= 1;
                ix -= 1;
                break;
            }
            // SAFETY: both indices are in the exclusive key tuple.
            unsafe { std::ptr::swap(key, previous_key) };
            // SAFETY: both indices are in the exclusive values array.
            unsafe { std::ptr::swap(value, previous_value) };
            jx -= 1;
        }
        ix += 1;
    }
    if size == built {
        return;
    }
    store_at(map_ptr.wrapping_add(1), size as u64);
    store_at(keys_ptr, ((size as u64) << 6) | ARITY);
    // OTP leaves the words behind both arrays as they are. A collection that goes through a heap
    // fragment object by object then takes them for a list cell, together with the header of the
    // next object, and crashes, as erl 29.1.1 does. Here they become one object without terms.
    let hole = (((built - size - 1) as u64) << 6) | POS_BIG;
    store_at(keys.wrapping_add(size), hole);
    store_at(values.wrapping_add(size), hole);
}

/// A flatmap's key tuple and parallel value array.
// Port of erts/emulator/beam/erl_map.h (flatmap_t, flatmap_get_keys, flatmap_get_values),
// OTP-29.1.1.
#[derive(Clone, Copy)]
pub struct MapRef<'h> {
    keys: &'h [u64],
    values: &'h [u64],
}

impl TryFrom<Term> for MapRef<'_> {
    type Error = WrongShape;

    /// `is_flatmap(term)`.
    #[inline(always)]
    fn try_from(term: Term) -> Result<Self, WrongShape> {
        let header = boxed_header(term).ok_or(WrongShape)?;
        if header != crate::MAP_HEADER_FLATMAP {
            return Err(WrongShape);
        }
        Ok(MapRef::from_flatmap(term))
    }
}

impl<'h> MapRef<'h> {
    /// Read the arrays of a map already dispatched as a flatmap.
    ///
    /// # Safety
    /// The caller must keep the flatmap and its key tuple live and unmoved for `'h`.
    // Port of erts/emulator/beam/erl_map.h (flatmap_val), OTP-29.1.1.
    #[inline(always)]
    pub unsafe fn flatmap_val(term: Term) -> Self {
        Self::from_flatmap(term)
    }

    /// `flatmap_val(term)` after dispatch has selected a flatmap.
    #[inline(always)]
    pub(crate) fn from_flatmap(term: Term) -> Self {
        debug_assert_eq!(boxed_header(term), Some(crate::MAP_HEADER_FLATMAP));
        let len = usize::try_from(boxed_word(term, 1)).unwrap();
        let keys = Term(boxed_word(term, 2));
        debug_assert_eq!(boxed_header(keys), Some((len as u64) << 6 | ARITY));
        Self {
            keys: boxed_words_at(keys, 1, len),
            values: boxed_words_at(term, 3, len),
        }
    }

    /// The key and value arrays.
    #[inline(always)]
    pub(crate) fn arrays(&self) -> (&'h [u64], &'h [u64]) {
        (self.keys, self.values)
    }

    /// The stored key and value arrays in map order.
    // Port of erts/emulator/beam/erl_map.h (flatmap_get_keys, flatmap_get_values), OTP-29.1.1.
    #[inline(always)]
    pub fn terms(&self) -> (&'h [Term], &'h [Term]) {
        // SAFETY: Term is transparent over u64 and the key tuple holds live Eterms.
        let keys =
            unsafe { std::slice::from_raw_parts(self.keys.as_ptr().cast(), self.keys.len()) };
        // SAFETY: Term is transparent over u64 and the value array holds live Eterms.
        let values =
            unsafe { std::slice::from_raw_parts(self.values.as_ptr().cast(), self.values.len()) };
        (keys, values)
    }

    /// `MAP_SZ`.
    #[inline(always)]
    pub fn len(self) -> usize {
        self.keys.len()
    }

    /// Whether the map has no pairs.
    #[inline(always)]
    pub fn is_empty(self) -> bool {
        self.keys.is_empty()
    }

    /// Pair `index` in stored key order.
    #[inline(always)]
    pub fn pair(self, index: usize) -> Option<(Term, Term)> {
        Some((Term(*self.keys.get(index)?), Term(*self.values.get(index)?)))
    }

    /// Find a value by exact Erlang key equality.
    // Port of erts/emulator/beam/erl_map.c:186-218 (erts_maps_get), OTP-29.1.1.
    #[inline]
    pub fn get(&self, key: Term) -> Option<Term> {
        let i = if key.is_immed() {
            self.keys.iter().position(|&k| k == key.0)
        } else {
            self.keys
                .iter()
                .position(|&k| crate::exact_eq(Term(k), key))
        }?;
        Some(Term(self.values[i]))
    }

    /// Iterate entries in stored key order.
    pub fn iter(&self) -> impl Iterator<Item = (Term, Term)> + '_ {
        self.keys
            .iter()
            .zip(self.values)
            .map(|(&key, &value)| (Term(key), Term(value)))
    }

    /// Iterate entries in reverse stored key order.
    pub fn iter_rev(&self) -> impl Iterator<Item = (Term, Term)> + '_ {
        self.keys
            .iter()
            .rev()
            .zip(self.values.iter().rev())
            .map(|(&key, &value)| (Term(key), Term(value)))
    }
}

/// `erts_validate_and_sort_flatmap`: insertion sort of the keys (and values) of a flatmap that
/// its builder just filled; `false` on a duplicate key.
///
/// Contract: `map` is a flatmap of the builder's factory heap whose keys and values are all
/// written and whose key tuple is owned by the same build.
// Port of erts/emulator/beam/erl_map.c (erts_validate_and_sort_flatmap), OTP-29.1.1.
pub fn validate_and_sort_flatmap(map: Term) -> bool {
    // SAFETY: the flatmap is live and exclusive to its builder.
    let map_ptr = unsafe { map.raw_ptr() }.cast_mut();
    let size = usize::try_from(load_at(map_ptr.wrapping_add(1))).unwrap();
    let keys_term = Term(load_at(map_ptr.wrapping_add(2)));
    // SAFETY: the map's key tuple is live and exclusive to the same builder.
    let keys = unsafe { keys_term.raw_ptr() }.cast_mut().wrapping_add(1);
    let values = map_ptr.wrapping_add(3);
    for ix in 1..size {
        let mut jx = ix;
        while jx > 0 {
            let key = keys.wrapping_add(jx);
            let previous_key = keys.wrapping_add(jx - 1);
            let a = Term(load_at(key));
            let b = Term(load_at(previous_key));
            // Port of erl_utils.h (erts_cmp_flatmap_keys), OTP-29.1.1.
            let order = match (a.as_atom(), b.as_atom()) {
                (Some(a), Some(b)) => a.0.cmp(&b.0),
                _ => crate::cmp_exact(a, b).cmp(&0),
            };
            match order {
                std::cmp::Ordering::Greater => break,
                std::cmp::Ordering::Equal => return false,
                std::cmp::Ordering::Less => {
                    // SAFETY: both indices are in the exclusive key tuple.
                    unsafe { std::ptr::swap(key, previous_key) };
                    // SAFETY: both indices are in the exclusive values array.
                    unsafe { std::ptr::swap(values.wrapping_add(jx), values.wrapping_add(jx - 1)) };
                    jx -= 1;
                }
            }
        }
    }
    true
}

/// Flatmap keys and values for a borrow of a term on the live source heap.
// Port of erts/emulator/beam/erl_map.h (flatmap_get_keys, flatmap_get_values), OTP-29.1.1.
#[inline(always)]
pub(crate) fn flatmap_view(term: &Term) -> Option<MapRef<'_>> {
    MapRef::try_from(*term).ok()
}

impl Term {
    /// Return the key tuple of a flatmap, preserving its identity.
    // Port of erts/emulator/beam/erl_map.c (erts_internal_map_to_tuple_keys_1), OTP-29.1.1.
    pub fn flatmap_keys_tuple(self) -> Option<Term> {
        (boxed_header(self)? == crate::MAP_HEADER_FLATMAP).then(|| Term(boxed_word(self, 2)))
    }

    /// Adopt an equal literal key tuple for a process-owned flatmap during merge.
    // Port of erts/emulator/beam/erl_map.c (flatmap_merge), OTP-29.1.1.
    pub fn flatmap_replace_keys(self, keys: Term) {
        debug_assert!(
            self.flatmap_keys_tuple()
                .is_some_and(|old| crate::exact_eq(old, keys))
        );
        write_tagged(self.0, 16 - 2, keys.bits());
    }
}
