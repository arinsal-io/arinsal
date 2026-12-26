//! Put and update on maps: flatmap insertion, growth of a full flatmap into a HAMT, and `maps:update`.
//!
//! Port of erts/emulator/beam/erl_map.c (`erts_maps_put`, `erts_maps_update`), OTP-29.1.1.

use super::hashmap_insert::hashmap_insert;
use super::{boxed, flatmap_keys_tuple, flatmap_on_heap, map_size, read_word, terms_at};
use crate::{
    FLATMAP_HEADER_WORDS, LIMIT, MAP_HEADER_FLATMAP, MapError, MapResult, POS_BIG_SUBTAG,
    is_atom_bits, merge,
};
use arinsal_term::raw::term_from_bits;
use arinsal_term::{HeapAlloc, Term, key_position};

/// The search of `erts_maps_put` and `erts_maps_update` for a key that is not one word, among the
/// `n` keys of a small map. Returns its place, or `n`, and has copied the values before it to
/// `hp`. Out of line, so that the search for an immediate key keeps the registers.
#[inline(never)]
fn copy_values_before_key(
    ks: *const u64,
    vs: *const u64,
    hp: *mut u64,
    n: usize,
    key: Term,
) -> usize {
    let found = key_position(terms_at(ks, n), key).unwrap_or(n);
    for i in 0..found {
        // SAFETY: i < n in both the existing and the reserved value arrays.
        unsafe { hp.wrapping_add(i).write(read_word(vs, i)) };
    }
    found
}

/// The flatmap branch of `erts_maps_put`.
// Port of erts/emulator/beam/erl_map.c:2111-2222 (erts_maps_put), OTP-29.1.1.
#[inline(always)]
pub(crate) fn flatmap_put<H: HeapAlloc + ?Sized>(
    map: Term,
    key: Term,
    value: Term,
    heap: &mut H,
) -> Term {
    // SAFETY: the caller checked that the term is a live flatmap.
    let mp = unsafe { map.raw_ptr() };
    let n = usize::try_from(read_word(mp, 1)).unwrap();
    if n == 0 {
        let need_words = FLATMAP_HEADER_WORDS + 1 + 2;
        let hp = heap.alloc_halloc(need_words);
        // SAFETY: HAlloc reserved a two-word key tuple before the new map.
        unsafe { hp.write(1 << 6) };
        // SAFETY: the one-key tuple has a slot after its arity word.
        unsafe { hp.wrapping_add(1).write(key.tagged_word()) };
        let m = hp.wrapping_add(2);
        // SAFETY: the four words following the tuple belong to the new map.
        unsafe { m.write(MAP_HEADER_FLATMAP) };
        // SAFETY: the one-entry map's second word holds its size.
        unsafe { m.wrapping_add(1).write(1) };
        // SAFETY: the one-entry map's third word holds its key tuple.
        unsafe { m.wrapping_add(2).write(boxed(hp).tagged_word()) };
        // SAFETY: the one-entry map has one value slot after its header.
        unsafe { m.wrapping_add(3).write(value.tagged_word()) };
        return boxed(m);
    }
    let keys = flatmap_keys_tuple(map);
    // SAFETY: the existing flatmap retains a live boxed key tuple.
    let ks = unsafe { keys.raw_ptr() }.wrapping_add(1);
    let vs = mp.wrapping_add(FLATMAP_HEADER_WORDS);
    let raw_key = key.tagged_word();

    // Only allocate for values, assuming the key tuple stays intact.
    let first = FLATMAP_HEADER_WORDS + n;
    let shp = heap.alloc_halloc(first);
    // SAFETY: HAlloc reserved the flatmap header followed by n value slots.
    unsafe { shp.write(MAP_HEADER_FLATMAP) };
    // SAFETY: the reserved flatmap prefix includes its size word.
    unsafe { shp.wrapping_add(1).write(n as u64) };
    // SAFETY: the reserved flatmap prefix includes its key tuple word.
    unsafe { shp.wrapping_add(2).write(keys.tagged_word()) };
    let hp = shp.wrapping_add(FLATMAP_HEADER_WORDS);
    let immed = key.is_immed();
    let mut i = 0;
    if immed {
        while i < n {
            if read_word(ks, i) == raw_key {
                break;
            }
            // SAFETY: i < n in both the existing and reserved value arrays.
            unsafe { hp.wrapping_add(i).write(read_word(vs, i)) };
            i += 1;
        }
    } else {
        i = copy_values_before_key(ks, vs, hp, n, key);
    }
    if i < n {
        if read_word(vs, i) == value.tagged_word() {
            heap.hrelease(shp.wrapping_add(first), shp);
            return map;
        }
        // SAFETY: i selects a reserved value slot because the key was found.
        unsafe { hp.wrapping_add(i).write(value.tagged_word()) };
        if i + 1 < n {
            // SAFETY: both disjoint value arrays have n - i - 1 entries after the edit.
            unsafe {
                std::ptr::copy_nonoverlapping(
                    vs.wrapping_add(i + 1),
                    hp.wrapping_add(i + 1),
                    n - i - 1,
                );
            }
        }
        return boxed(shp);
    }

    // The map grows.
    if n >= LIMIT {
        heap.hrelease(shp.wrapping_add(first), shp);
        return put_grow_to_hashmap(map, n, key, value, heap);
    }
    flatmap_put_grow(n, ks, vs, key, shp, value, heap)
}

/// `erts_maps_put` with a key the flatmap is known not to hold (`1 <= n` keys): what
/// `erts_maps_put` does after its key search missed, for a caller that has already searched.
// Port of erts/emulator/beam/erl_map.c:2163-2222 (erts_maps_put, "the map will grow"),
// OTP-29.1.1.
#[inline(always)]
pub(crate) fn flatmap_put_absent<H: HeapAlloc + ?Sized>(
    map: Term,
    key: Term,
    value: Term,
    heap: &mut H,
) -> Term {
    let n = map_size(map);
    if n >= LIMIT {
        return put_grow_to_hashmap(map, n, key, value, heap);
    }
    let (keys, values) = flatmap_on_heap(map, heap).terms();
    let ks = keys.as_ptr().cast();
    let vs = values.as_ptr().cast();
    // The allocation `erts_maps_put` makes for the values before its search.
    let shp = heap.alloc_halloc(FLATMAP_HEADER_WORDS + n);
    flatmap_put_grow(n, ks, vs, key, shp, value, heap)
}

/// The tail of `erts_maps_put` for a flatmap of `n < MAP_SMALL_MAP_LIMIT` keys that gains
/// `key`: the first allocation (`shp`, `MAP_HEADER_FLATMAP_SZ + n` words) becomes the new key
/// tuple, and the pairs are copied in key order into it and a new flatmap.
// Port of erts/emulator/beam/erl_map.c:2171-2222 (erts_maps_put), OTP-29.1.1.
#[inline(always)]
fn flatmap_put_grow<H: HeapAlloc + ?Sized>(
    n: usize,
    ks: *const u64,
    vs: *const u64,
    key: Term,
    shp: *mut u64,
    value: Term,
    heap: &mut H,
) -> Term {
    let raw_key = key.tagged_word();
    // Still a small map: the new key tuple reuses the first allocation.
    // SAFETY: shp is still reserved and holds the arity plus n + 1 keys.
    unsafe { shp.write(((n + 1) as u64) << 6) };
    let hp = heap.alloc_halloc(FLATMAP_HEADER_WORDS + n + 1);
    // SAFETY: the second HAlloc reserved the new flatmap header and values.
    unsafe { hp.write(MAP_HEADER_FLATMAP) };
    // SAFETY: the reserved flatmap prefix includes its size word.
    unsafe { hp.wrapping_add(1).write((n + 1) as u64) };
    // SAFETY: the reserved flatmap prefix includes its key tuple word.
    unsafe { hp.wrapping_add(2).write(boxed(shp).tagged_word()) };
    let mut ks = ks;
    let mut vs = vs;
    let mut kp = shp.wrapping_add(1);
    let mut vp = hp.wrapping_add(FLATMAP_HEADER_WORDS);
    let mut remaining = n;

    macro_rules! copy_pair {
        ($old_key:expr) => {{
            // SAFETY: remaining counts initialized source slots and reserved destination slots.
            unsafe { kp.write($old_key) };
            // SAFETY: values have the same number of slots as keys.
            unsafe { vp.write(read_word(vs, 0)) };
            ks = ks.wrapping_add(1);
            vs = vs.wrapping_add(1);
            kp = kp.wrapping_add(1);
            vp = vp.wrapping_add(1);
            remaining -= 1;
        }};
    }
    macro_rules! copy_prefix {
        ($atom:literal, $float:literal) => {
            while remaining != 0 {
                let old_key = read_word(ks, 0);
                let both_atoms = $atom && is_atom_bits(old_key);
                if arinsal_term::erts_cmp_flatmap_keys::<$float>(
                    term_from_bits(old_key),
                    key,
                    both_atoms,
                ) >= 0
                {
                    break;
                }
                copy_pair!(old_key);
            }
        };
    }

    // Hoist the incoming key's tag as in the compiled erts ordered copy loop.
    if is_atom_bits(raw_key) {
        copy_prefix!(true, false);
    } else if raw_key & 1 != 0 {
        copy_prefix!(false, false);
    } else {
        copy_prefix!(false, true);
    }

    // SAFETY: both arrays have n + 1 slots, and at most n pairs have been copied.
    unsafe { kp.write(raw_key) };
    // SAFETY: the insertion uses the corresponding reserved value slot.
    unsafe { vp.write(value.tagged_word()) };
    kp = kp.wrapping_add(1);
    vp = vp.wrapping_add(1);

    while remaining != 0 {
        copy_pair!(read_word(ks, 0));
    }
    // SAFETY: the tuple's allocation has one more word after the inserted key and old keys.
    unsafe { kp.write(POS_BIG_SUBTAG) };
    boxed(hp)
}

/// `erts_maps_put` on a full flatmap: builds the HAMT with the extra pair, out of line so the
/// flatmap path keeps a small frame.
#[cold]
#[inline(never)]
fn put_grow_to_hashmap<H: HeapAlloc + ?Sized>(
    map: Term,
    size: usize,
    key: Term,
    value: Term,
    heap: &mut H,
) -> Term {
    merge::hashmap_from_flatmap(map, size, Some((key, value)), heap)
}

/// `Map#{Key := Value}` / `maps:update/3`. Reports `Badkey` when the key is absent.
// Port of erts/emulator/beam/erl_map.c:2036-2103 (erts_maps_update), OTP-29.1.1.
#[inline(always)]
pub fn update<H: HeapAlloc + ?Sized>(
    map: Term,
    key: Term,
    value: Term,
    heap: &mut H,
) -> MapResult<Term> {
    update_with_freshness(map, key, value, heap).map(|(result, _)| result)
}

/// Exact update with the result's allocation status for the map token. `None` means
/// the source was returned, `Some(true)` a fresh flatmap and `Some(false)` a fresh HAMT.
// Port of erts/emulator/beam/erl_map.c:2036-2103 (erts_maps_update), OTP-29.1.1.
#[inline(always)]
pub fn update_with_freshness<H: HeapAlloc + ?Sized>(
    map: Term,
    key: Term,
    value: Term,
    heap: &mut H,
) -> MapResult<(Term, Option<bool>)> {
    if !map.is_flatmap() {
        crate::checked_header(map)?;
        let updated = hashmap_insert(map, key, value, true, heap);
        return (!updated.is_non_value())
            .then_some((updated, (updated != map).then_some(false)))
            .ok_or(MapError::Badkey(key));
    }
    // SAFETY: the checked header selected the live flatmap branch.
    let mp = unsafe { map.raw_ptr() };
    let n = usize::try_from(read_word(mp, 1)).unwrap();
    if n == 0 {
        return Err(MapError::Badkey(key));
    }
    let keys = flatmap_keys_tuple(map);
    // SAFETY: the existing map references a live key tuple across HAlloc.
    let ks = unsafe { keys.raw_ptr() }.wrapping_add(1);
    let mut vs = mp.wrapping_add(FLATMAP_HEADER_WORDS);
    let need = FLATMAP_HEADER_WORDS + n;
    let start = heap.alloc_halloc(need);
    // SAFETY: HAlloc reserved the flatmap header followed by n values.
    unsafe { start.write(MAP_HEADER_FLATMAP) };
    // SAFETY: the reserved flatmap prefix includes its size word.
    unsafe { start.wrapping_add(1).write(n as u64) };
    // SAFETY: the reserved flatmap prefix includes its key tuple word.
    unsafe { start.wrapping_add(2).write(keys.tagged_word()) };
    let mut hp = start.wrapping_add(FLATMAP_HEADER_WORDS);

    let mut i = 0;
    if key.is_immed() {
        while i < n && read_word(ks, i) != key.tagged_word() {
            // SAFETY: i < n in both the source and reserved value arrays.
            unsafe { hp.write(read_word(vs, 0)) };
            hp = hp.wrapping_add(1);
            vs = vs.wrapping_add(1);
            i += 1;
        }
    } else {
        i = copy_values_before_key(ks, vs, hp, n, key);
        hp = hp.wrapping_add(i);
        vs = vs.wrapping_add(i);
    }
    if i == n {
        heap.hrelease(start.wrapping_add(need), start);
        return Err(MapError::Badkey(key));
    }
    if read_word(vs, 0) == value.tagged_word() {
        heap.hrelease(start.wrapping_add(need), start);
        return Ok((map, None));
    }
    // SAFETY: the key was found, so hp points to its reserved value slot.
    unsafe { hp.write(value.tagged_word()) };
    i += 1;
    if i < n {
        // SAFETY: both disjoint arrays have n - i values after the replaced slot.
        unsafe { std::ptr::copy_nonoverlapping(vs.wrapping_add(1), hp.wrapping_add(1), n - i) };
    }
    Ok((boxed(start), Some(true)))
}
