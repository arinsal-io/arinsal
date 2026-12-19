//! OTP 29.1.1 flatmaps and 64-bit HAMT maps.
//!
//! Flatmap atoms compare by atom-table index (`erl_utils.h:267`), while other
//! keys compare in exact term order. For example, if `zzzz_new` is interned
//! before `aaaa_new`, `maps:to_list/1` returns `zzzz_new` first. The generated
//! OTP `atom.names` table gives Arinsal the same predefined atom indices;
//! later atom indices depend on first intern order. Normal OTP 29.1.1 uses
//! unsalted `erts_internal_hash` for HAMT keys. Trie iteration visits slots
//! from 0 to 15 at each depth, independently of insertion order.
// Port of erts/emulator/beam/erl_map.c, OTP-29.1.1.
#![deny(unsafe_code)]
#![deny(
    clippy::cast_possible_truncation,
    clippy::multiple_unsafe_ops_per_block
)]

use arinsal_term::raw::{Cons, Tuple};
use arinsal_term::{Header, HeapAlloc, Term, atoms, cmp_exact, exact_eq, internal_hash};

pub use arinsal_term::flat_key_cmp as cmp_flatmap_keys;
/// Return the node's empty flatmap literal without allocating heap words.
pub use arinsal_term::global_empty_map as erts_empty_map;
mod merge;
#[allow(unsafe_code)]
mod raw;
pub use merge::{
    HashmapFromPairs, HashmapMergeContext, MAP_MERGE_LOOP_FACTOR, flatmap_if_small, flatmap_merge,
    from_keys, from_list, hashmap_merge, map_merge_mixed_hashmap, merge,
};
pub use raw::flatmap_from_validated_list;
pub use raw::{
    ConsCursor, beam_jit_get_map_elements, erts_hashmap_insert, erts_internal_map_next_3, update,
};
use raw::{boxed, hashmap_delete, hashmap_insert};

const MAP: u64 = 0x2c;
/// Port of erts/emulator/beam/erl_map.h:185 (MAP_HEADER_FLATMAP), OTP-29.1.1.
const MAP_HEADER_FLATMAP: u64 = Header::make_map_header(0, 1, 0).bits();
/// Maximum input length built directly as a flatmap (`MAP_SMALL_MAP_LIMIT`).
// Port of erts/emulator/beam/erl_map.h:96, OTP-29.1.1.
pub const LIMIT: usize = 32;

/// Map operation error.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MapError {
    /// `{badmap, Term}`.
    Badmap(Term),
    /// `{badkey, Key}`.
    Badkey(Term),
    /// Invalid iterator term or path.
    Badarg(Term),
}

/// Map operation result.
pub type MapResult<T> = Result<T, MapError>;

/// A map whose tag has been checked once for one map operation.
/// This matches the checked map pointer used inside erts map BIFs.
#[derive(Clone, Copy)]
pub struct CheckedMap {
    map: Term,
    header: Header,
}

/// The flatmap or HAMT branch selected after checking a map's tag.
pub enum CheckedMapKind {
    /// The map uses flatmap storage.
    Flatmap(CheckedFlatMap),
    /// The map uses HAMT storage.
    Hashmap(CheckedHashMap),
}

/// A checked flatmap pointer.
#[derive(Clone, Copy)]
pub struct CheckedFlatMap(CheckedMap);

/// A checked HAMT pointer.
#[derive(Clone, Copy)]
pub struct CheckedHashMap(CheckedMap);

impl CheckedMap {
    /// The checked map term.
    pub fn term(self) -> Term {
        self.map
    }

    /// Number of key-value pairs.
    #[inline(always)]
    pub fn size(self) -> usize {
        raw::map_size(self.map)
    }

    /// Looks up a key without repeating the map tag check.
    // Port of erts/emulator/beam/erl_map.c:2424-2474 (erts_maps_get), OTP-29.1.1.
    pub fn get(self, key: Term) -> Option<Term> {
        lookup_header(self.map, key, self.header)
    }

    /// Selects flatmap or HAMT storage after the map tag check.
    #[inline(always)]
    pub fn kind(self) -> CheckedMapKind {
        if self.header.map_kind() != 0 {
            CheckedMapKind::Hashmap(CheckedHashMap(self))
        } else {
            CheckedMapKind::Flatmap(CheckedFlatMap(self))
        }
    }
}

impl CheckedFlatMap {
    /// The checked map term.
    pub fn term(self) -> Term {
        self.0.term()
    }

    /// Number of key-value pairs.
    pub fn size(self) -> usize {
        self.0.size()
    }

    /// Key and value stored at `index` of the key and value arrays.
    ///
    /// Port of the `kptr`/`vptr` array reads in erts/emulator/beam/external.c (MAP_DEF,
    /// ENC_MAP_PAIR), OTP-29.1.1.
    #[inline(always)]
    pub fn pair_at(self, index: usize) -> Option<(Term, Term)> {
        raw::flatmap_ref(&self).pair(index)
    }

    /// `Map#{Key => Value}` on this flatmap, without repeating the map tag check.
    // Port of erts/emulator/beam/erl_map.c:2111-2222 (erts_maps_put, flatmap branch),
    // OTP-29.1.1.
    #[inline(always)]
    pub fn put<H: HeapAlloc + ?Sized>(self, key: Term, value: Term, heap: &mut H) -> Term {
        raw::flatmap_put(self.term(), key, value, heap)
    }

    /// `Map#{Key := Value}` on this flatmap, without repeating the map tag check. Reports
    /// `Badkey` when the key is absent.
    // Port of erts/emulator/beam/erl_map.c:2036-2103 (erts_maps_update, flatmap branch),
    // OTP-29.1.1.
    #[inline(always)]
    pub fn update<H: HeapAlloc + ?Sized>(
        self,
        key: Term,
        value: Term,
        heap: &mut H,
    ) -> MapResult<Term> {
        raw::flatmap_update(self.term(), key, value, heap)
    }
}

impl CheckedHashMap {
    /// The checked map term.
    pub fn term(self) -> Term {
        self.0.term()
    }

    /// Number of key-value pairs.
    pub fn size(self) -> usize {
        self.0.size()
    }

    /// Looks up a key with the hash already computed by the caller.
    // Port of erts_hashmap_get (erl_map.c:2424-2474), OTP-29.1.1.
    #[inline]
    pub fn get_with_hash(self, key: Term, hash: u64) -> Option<Term> {
        lookup_hash(self.term(), key, hash)
    }
}

fn check(map: Term) -> MapResult<()> {
    // Port of erts/emulator/beam/erl_term.h:1317 (is_map), OTP-29.1.1.
    checked_header(map).map(|_| ())
}

#[inline(always)]
fn checked_header(map: Term) -> MapResult<Header> {
    map.header()
        .map(Header::from_bits)
        .filter(|header| header.thing_subtag() == MAP)
        .ok_or(MapError::Badmap(map))
}

const ATOM_TAG: u64 = 0x0b;

// Port of erts/emulator/beam/erl_term.h (is_atom): the primary and immediate tag of an atom.
#[inline(always)]
fn is_atom_bits(word: u64) -> bool {
    word & 0x3f == ATOM_TAG
}

/// Flatmap key order (atoms by atom index), as erts `CMP_TERM` for flatmap keys.
#[inline(always)]
pub fn flatmap_key_cmp(a: Term, b: Term) -> isize {
    cmp_flatmap_keys(a, b)
}

// Port of the exact-mode term path in erts/emulator/beam/utils.c:1658-2735
// (erts_cmp_compound), OTP-29.1.1; cmp_exact keeps compounds on the shared work stack.
fn exact_cmp(a: Term, b: Term, flat_atom: bool) -> isize {
    if flat_atom && let (Some(a), Some(b)) = (a.as_atom(), b.as_atom()) {
        return a.0 as isize - b.0 as isize;
    }
    cmp_exact(a, b)
}

fn unique(pairs: &[(Term, Term)]) -> Vec<(Term, Term)> {
    let mut sorted: Vec<_> = pairs.iter().copied().enumerate().collect();
    sorted.sort_by(|a, b| cmp_flatmap_keys(a.1.0, b.1.0).cmp(&0).then(a.0.cmp(&b.0)));
    let mut out: Vec<(Term, Term)> = Vec::with_capacity(sorted.len());
    for (_, pair) in sorted {
        if out.last().is_some_and(|last| exact_eq(last.0, pair.0)) {
            *out.last_mut().unwrap() = pair;
        } else {
            out.push(pair);
        }
    }
    out
}
fn flat<H: HeapAlloc + ?Sized>(pairs: &[(Term, Term)], heap: &mut H) -> Term {
    let ks: Vec<Term> = pairs.iter().map(|p| p.0).collect();
    let vs: Vec<Term> = pairs.iter().map(|p| p.1).collect();
    merge::flatmap_from_sorted(&ks, &vs, heap)
}
fn build_hamt<H: HeapAlloc + ?Sized>(pairs: &[(Term, Term)], heap: &mut H) -> Term {
    // Port of erts/emulator/beam/erl_map.c:712-759 (erts_hashmap_from_ks_and_vs_extra), OTP-29.1.1.
    let mut random = || arinsal_erts_process::sched_random::erts_sched_local_random(0);
    arinsal_term::build_hamt_from_unique_with_random(pairs, heap, &mut random)
}
// Port of erts/emulator/beam/erl_map.h:178-205 (HAMT headers), OTP-29.1.1.
const fn header(kind: u64, bitmap: u16) -> u64 {
    Header::make_map_header(kind, if kind >= 2 { 1 } else { 0 }, bitmap).bits()
}
/// Validate a map once for one BIF operation.
// Port of erts/emulator/beam/erl_map.c:3636-3710, OTP-29.1.1.
#[inline(always)]
pub fn checked_map(map: Term) -> MapResult<CheckedMap> {
    let header = checked_header(map)?;
    Ok(CheckedMap { map, header })
}

/// `map_size(Map)`.
pub fn size(map: Term) -> MapResult<usize> {
    // Port of erts/emulator/beam/erl_map.c:1380-1399, OTP-29.1.1.
    checked_map(map).map(CheckedMap::size)
}
/// Lookup; `Ok(None)` when the key is absent.
#[inline]
pub fn get(map: Term, key: Term) -> MapResult<Option<Term>> {
    let header = checked_header(map)?;
    Ok(lookup_header(map, key, header))
}

/// Returns a pointer to the stored value while the owning process heap remains unmoved.
// Port of erts/emulator/beam/erl_map.c:186-217 (erts_maps_get), OTP-29.1.1.
pub fn get_ptr(map: Term, key: Term) -> MapResult<Option<*const Term>> {
    let header = checked_header(map)?;
    Ok(raw::get_ptr(map, key, header))
}

/// Looks up a key using the hash already computed by a native caller.
// Port of erts/emulator/beam/beam_common.c:1775-1799 (get_map_element), OTP-29.1.1.
#[inline]
pub fn get_with_hash(map: Term, key: Term, hash: u64) -> MapResult<Option<Term>> {
    let header = checked_header(map)?;
    Ok(lookup_header_with_hash(map, key, header, hash))
}

/// Fetches BEAM's staged `{key, destination, hash}` map-element triplets.
// Port of beam_jit_get_map_elements (beam_jit_common.cpp:706-760), OTP-29.1.1.
pub fn get_map_elements(map: Term, staged: &mut [Term], count: usize) -> MapResult<bool> {
    let checked = checked_map(map)?;
    debug_assert!(staged.len() >= count.saturating_mul(3));
    if count == 0 {
        return Ok(true);
    }
    match checked.kind() {
        CheckedMapKind::Flatmap(flatmap) => {
            if flatmap.size() == 0 {
                return Ok(false);
            }
            let view = raw::flatmap_ref(&flatmap);
            let mut next = 0;
            for (key, value) in view.iter() {
                if exact_eq(key, staged[next * 3]) {
                    staged[next * 3 + 1] = value;
                    next += 1;
                    if next == count {
                        return Ok(true);
                    }
                }
            }
            Ok(false)
        }
        CheckedMapKind::Hashmap(hashmap) => {
            for index in 0..count {
                let key_index = index * 3;
                let Some(value) =
                    hashmap.get_with_hash(staged[key_index], staged[key_index + 2].tagged_word())
                else {
                    return Ok(false);
                };
                staged[key_index + 1] = value;
            }
            Ok(true)
        }
    }
}

fn lookup_header(map: Term, key: Term, h: Header) -> Option<Term> {
    if h.map_kind() == 0 {
        return flatmap_get(map, key);
    }
    lookup_hash(map, key, internal_hash(key))
}

#[inline(always)]
fn lookup_header_with_hash(map: Term, key: Term, h: Header, hash: u64) -> Option<Term> {
    if h.map_kind() == 0 {
        return flatmap_get(map, key);
    }
    lookup_hash(map, key, hash)
}

// Port of erts/emulator/beam/erl_map.c:2424-2474 (erts_hashmap_get), OTP-29.1.1.
#[inline(always)]
fn lookup_hash(map: Term, key: Term, hash: u64) -> Option<Term> {
    let value = raw::hashmap_get_ptr(map, key, hash)?;
    Some(raw::read_get_ptr(value))
}

/// Flatmap half of `erts_maps_get`: word compare for an immediate key, `EQ` otherwise.
// Port of erts/emulator/beam/erl_map.c:189-217 (erts_maps_get), OTP-29.1.1.
fn flatmap_get(map: Term, key: Term) -> Option<Term> {
    let value = raw::flatmap_get_ptr(map, key)?;
    Some(raw::read_get_ptr(value))
}

/// `maps:find/2` value lookup.
#[inline]
pub fn find(map: Term, key: Term) -> MapResult<Option<Term>> {
    // Port of erts/emulator/beam/erl_map.c:225-242 (maps_find_2), OTP-29.1.1:
    // is_map, then erts_maps_get. Absent is `error`; a non-map is `{badmap, Map}`.
    let header = checked_header(map)?;
    Ok(lookup_header(map, key, header))
}
/// `maps:is_key/2`.
pub fn is_key(map: Term, key: Term) -> MapResult<bool> {
    Ok(get(map, key)?.is_some())
}

/// `maps:remove/2`.
pub fn remove<H: HeapAlloc + ?Sized>(map: Term, key: Term, heap: &mut H) -> MapResult<Term> {
    let checked = checked_map(map)?;
    if map.is_hashmap() {
        let result = hashmap_delete(map, key, checked.size(), heap, None);
        Ok(if result.is_non_value() { map } else { result })
    } else {
        Ok(flatmap_take(map, key, heap, None).unwrap_or(map))
    }
}

/// `maps:take/2`: the value under `key` and the map without it, or `None` when absent.
pub fn take<H: HeapAlloc + ?Sized>(
    map: Term,
    key: Term,
    heap: &mut H,
) -> MapResult<Option<(Term, Term)>> {
    maps_take(map, key, heap)
}

// Port of erts/emulator/beam/erl_map.c:1943-2041 (erts_maps_take), OTP-29.1.1.
fn maps_take<H: HeapAlloc + ?Sized>(
    map: Term,
    key: Term,
    heap: &mut H,
) -> MapResult<Option<(Term, Term)>> {
    let checked = checked_map(map)?;
    if !map.is_hashmap() {
        let mut value = None;
        let Some(map) = flatmap_take(map, key, heap, Some(&mut value)) else {
            return Ok(None);
        };
        return Ok(Some((value.expect("take writes the selected value"), map)));
    }
    let mut value = None;
    let res = hashmap_delete(map, key, checked.size(), heap, Some(&mut value));
    Ok(value.map(|value| (value, res)))
}

/// The flatmap branch of `erts_maps_take`: one pass that assumes the key exists, copying the
/// other keys and values as it searches, and releases the output when it does not.
// Port of erts/emulator/beam/erl_map.c:1947-2033 (erts_maps_take), OTP-29.1.1.
fn flatmap_take<H: HeapAlloc + ?Sized>(
    map: Term,
    key: Term,
    heap: &mut H,
    value: Option<&mut Option<Term>>,
) -> Option<Term> {
    let n = raw::map_size(map);
    if n == 0 {
        return None;
    }
    // Removing the last key leaves the empty map, the global literal: nothing is built.
    let need_words = if n == 1 {
        0
    } else {
        n + FLATMAP_HEADER_WORDS + n - 1
    };
    let (output, start, [view]) = raw::produce_with_flatmaps(heap, need_words, [map]);
    let (ks, vs) = view.terms();
    // The key tuple (arity word, then keys) is followed by the map header and the values.
    let value_at = n + FLATMAP_HEADER_WORDS;
    let found = if key.is_immed() {
        let mut i = 0;
        while i < n {
            if ks[i] == key {
                break;
            } else if i + 1 < n {
                output[i + 1].write(ks[i].tagged_word());
                output[value_at + i].write(vs[i].tagged_word());
            }
            i += 1;
        }
        (i < n).then_some(i)
    } else {
        let mut i = 0;
        while i < n {
            if exact_eq(ks[i], key) {
                break;
            } else if i + 1 < n {
                output[i + 1].write(ks[i].tagged_word());
                output[value_at + i].write(vs[i].tagged_word());
            }
            i += 1;
        }
        (i < n).then_some(i)
    };
    let Some(found) = found else {
        heap.hrelease(start.wrapping_add(need_words), start);
        return None;
    };
    if let Some(output) = value {
        *output = Some(vs[found]);
    }
    if n == 1 {
        return Some(erts_empty_map());
    }
    let (tuple, rest) = output.split_at_mut(n);
    let (header, values) = rest.split_at_mut(FLATMAP_HEADER_WORDS);
    tuple[0].write(((n - 1) as u64) << 6);
    raw::copy_terms(&mut tuple[found + 1..], &ks[found + 1..]);
    raw::copy_terms(&mut values[found..], &vs[found + 1..]);
    header[0].write(MAP_HEADER_FLATMAP);
    header[1].write((n - 1) as u64);
    header[2].write(boxed(start).tagged_word());
    // The map header follows the key tuple inside the allocated block.
    Some(boxed(start.wrapping_add(n)))
}

/// One `erts_internal:map_next/3` step over a whole flatmap: the `{K, V, Next}` chain ending
/// in `none` (`list_mode == false`), or `[{K, V} | Acc]` for every association.
// Port of erts/emulator/beam/erl_map.c:3710-3735 (erts_internal_map_next_3), OTP-29.1.1.
pub fn flatmap_next<H: HeapAlloc + ?Sized>(
    map: Term,
    list_mode: bool,
    acc: Term,
    heap: &mut H,
) -> MapResult<Term> {
    let checked = checked_map(map)?;
    let CheckedMapKind::Flatmap(_) = checked.kind() else {
        return Err(MapError::Badarg(map));
    };
    Ok(raw::flatmap_next(map, list_mode, acc, heap))
}

// erts MAP_HEADER_FLATMAP_SZ: header, size, key tuple.
const FLATMAP_HEADER_WORDS: usize = 3;
const POS_BIG_SUBTAG: u64 = 0x08;

/// `Map#{Key => Value}` / `maps:put/3`.
// Port of erts/emulator/beam/erl_map.c:2105-2232 (erts_maps_put), OTP-29.1.1.
pub fn put<H: HeapAlloc + ?Sized>(
    map: Term,
    key: Term,
    value: Term,
    heap: &mut H,
) -> MapResult<Term> {
    if map.is_flatmap() {
        return Ok(raw::flatmap_put(map, key, value, heap));
    }
    check(map)?;
    Ok(put_hashmap(map, key, value, heap))
}

/// `erts_maps_put` on a HAMT, out of line so the flatmap path keeps a small frame.
#[inline(never)]
fn put_hashmap<H: HeapAlloc + ?Sized>(map: Term, key: Term, value: Term, heap: &mut H) -> Term {
    hashmap_insert(map, key, value, false, heap)
}

/// Build a map from pairs; the last value for a key wins.
pub fn from_pairs<H: HeapAlloc + ?Sized>(pairs: &[(Term, Term)], heap: &mut H) -> Term {
    // Port of erts/emulator/beam/erl_map.c:644-827, OTP-29.1.1.
    let entries = unique(pairs);
    if entries.len() <= LIMIT {
        flat(&entries, heap)
    } else {
        build_hamt(&entries, heap)
    }
}
/// Build an empty flatmap.
pub fn new<H: HeapAlloc + ?Sized>(heap: &mut H) -> Term {
    flat(&[], heap)
}
/// Iterate entries in the order of `maps:to_list/1`.
pub fn iter(map: Term) -> MapResult<MapIter> {
    // Port of erts/emulator/beam/erl_map.c:2320-2410, OTP-29.1.1.
    let checked = checked_map(map)?;
    let mut entries = Vec::with_capacity(checked.size());
    match checked.kind() {
        CheckedMapKind::Flatmap(flatmap) => entries.extend(raw::flatmap_ref(&flatmap).iter()),
        CheckedMapKind::Hashmap(_) => entries.extend(arinsal_term::hashmap_pairs(map).unwrap()),
    }
    Ok(MapIter {
        entries: entries.into_iter(),
    })
}
/// Iterator valid while the source heap is live.
pub struct MapIter {
    entries: std::vec::IntoIter<(Term, Term)>,
}
impl Iterator for MapIter {
    type Item = (Term, Term);
    fn next(&mut self) -> Option<Self::Item> {
        self.entries.next()
    }
}
/// `maps:to_list/1` pairs in native iteration order.
pub fn to_list(map: Term) -> MapResult<Vec<(Term, Term)>> {
    Ok(iter(map)?.collect())
}
/// Pair order used by ordinary `term_to_binary/1` map encoding.
/// HAMT pairs are reversed because `external.c` pushes children onto a LIFO stack.
pub fn term_to_binary_pairs(map: Term) -> MapResult<Vec<(Term, Term)>> {
    // Port of erts/emulator/beam/erl_map.c:238-267, OTP-29.1.1.
    // Port of erts/emulator/beam/external.c:3745-3822 (MAP_DEF), OTP-29.1.1.
    let mut pairs = to_list(map)?;
    if map.is_hashmap() {
        pairs.reverse();
    }
    Ok(pairs)
}
/// `maps:keys/1` in native iteration order.
pub fn keys(map: Term) -> MapResult<Vec<Term>> {
    Ok(iter(map)?.map(|(k, _)| k).collect())
}
/// `maps:values/1` in native iteration order.
pub fn values(map: Term) -> MapResult<Vec<Term>> {
    Ok(iter(map)?.map(|(_, v)| v).collect())
}

/// Iterate a flatmap's keys or values in the reverse order used to build
/// `maps:keys/1` and `maps:values/1` result lists.
///
/// Port of erts/emulator/beam/erl_map.c:1207-1241 and :2262-2298, OTP-29.1.1.
pub fn flatmap_projection(
    map: &CheckedFlatMap,
    keys: bool,
) -> impl DoubleEndedIterator<Item = Term> + ExactSizeIterator + '_ {
    let (map_keys, values) = raw::flatmap_ref(map).terms();
    let terms = if keys { map_keys } else { values };
    terms.iter().copied()
}

/// Build `maps:keys/1` or `maps:values/1` for a flatmap from its stored array.
///
/// Port of the indexed flatmap loops in `maps_keys_1_helper` and
/// `maps_values_1_helper`, erts/emulator/beam/erl_map.c:1207-1241 and :2262-2298,
/// OTP-29.1.1.
pub fn flatmap_projection_list<H: HeapAlloc + ?Sized>(
    map: CheckedFlatMap,
    keys: bool,
    heap: &mut H,
) -> Term {
    let mut output = ConsCursor::halloc(heap, map.size());
    let (map_keys, values) = raw::flatmap_on_heap(map.term(), heap).terms();
    let terms = if keys { map_keys } else { values };
    for &term in terms.iter().rev() {
        output.cons(term);
    }
    output.res()
}

/// Lookup several keys; absent keys return `None`.
pub fn get_many(map: Term, keys: &[Term]) -> MapResult<Vec<Option<Term>>> {
    check(map)?;
    keys.iter().map(|key| get(map, *key)).collect()
}

const NONE: Term = Term::atom(atoms::NONE);

/// `maps:iterator/1` or `maps:iterator/2` with `ordered = true`.
/// The initial terms are `[0 | Map]` and `[SortedKeys | Map]` respectively.
pub fn iterator_term<H: HeapAlloc + ?Sized>(
    map: Term,
    ordered: bool,
    heap: &mut H,
) -> MapResult<Term> {
    // Port of erts/emulator/beam/erl_map.c:3620-3744, OTP-29.1.1.
    iterator_term_order(map, if ordered { Some(false) } else { None }, heap)
}

/// `maps:iterator(Map, reversed)` with descending exact term order.
pub fn iterator_term_reversed<H: HeapAlloc + ?Sized>(map: Term, heap: &mut H) -> MapResult<Term> {
    iterator_term_order(map, Some(true), heap)
}

fn iterator_term_order<H: HeapAlloc + ?Sized>(
    map: Term,
    ordered: Option<bool>,
    heap: &mut H,
) -> MapResult<Term> {
    check(map)?;
    let mut keys = if ordered.is_some() {
        keys(map)?
    } else {
        Vec::new()
    };
    if let Some(reverse) = ordered {
        keys.sort_by(|a, b| exact_cmp(*a, *b, false).cmp(&0));
        if reverse {
            keys.reverse();
        }
    }
    let mut output = ConsCursor::halloc(heap, keys.len() + 1);
    let mut path = if ordered.is_some() {
        Term::NIL
    } else {
        Term::small(0).unwrap()
    };
    for key in keys.into_iter().rev() {
        path = output.cell(key, path);
    }
    Ok(output.cell(path, map))
}

/// `maps:next/1` on an iterator term. Returns `none` at exhaustion.
// Port of lib/stdlib/src/maps.erl (next/1) and erts/emulator/beam/erl_map.c
// (erts_internal_map_next_3), OTP-29.1.1.
pub fn next_term<H: HeapAlloc + ?Sized>(
    iterator: Term,
    heap: &mut H,
    fcalls: &mut i32,
) -> MapResult<Term> {
    if iterator == NONE || Tuple::try_from(iterator).is_ok_and(|tuple| tuple.arity() == 3) {
        return Ok(iterator);
    }
    let (path, map) = Cons::try_from(iterator)
        .map_err(|_| MapError::Badarg(iterator))?
        .pair();
    erts_internal_map_next_3(heap, fcalls, [path, map, Term::atom(atoms::ITERATOR)])
        .ok_or(MapError::Badarg(iterator))
}
