//! Port of erts/emulator/beam/beam_common.c (native map instructions), OTP-29.1.1.

use super::set_map_error;
use crate::ProcessHeapHandle;
use crate::raw::beam_common_ffi::read_term;
use arinsal_beamasm::{ProcessHeader, SchedulerRegisters};
use arinsal_maps::{MapError, erts_empty_map, erts_hashmap_insert, flatmap_key_cmp};
use arinsal_term::raw::{Tuple, make_boxed};
use arinsal_term::{HeapFactory, Term, exact_eq};

const MAP_SMALL_MAP_LIMIT: usize = 32;
const MAP_HEADER_FLATMAP: u64 = 0x12c;
const MAP_HEADER_FLATMAP_SZ: usize = 3;
const POS_BIG_SUBTAG: u64 = 0x08;

// Port of erts/emulator/beam/beam_common.c:1844-1860 (GET_TERM), OTP-29.1.1.
#[inline(always)]
fn get_term(data: *const Term, index: usize, reg: *const Term, stack: *const u64) -> Term {
    let descriptor = read_term(data, index);
    let word = descriptor.word();
    match word & 0x0f {
        0x03 => read_term(reg, (word >> 4) as usize),
        0x07 => read_term(stack.cast(), (word >> 4) as usize),
        _ => descriptor,
    }
}

// Port of erts/emulator/beam/beam_common.c:1888-1890 (HeapWordsLeft and GC), OTP-29.1.1.
#[inline(always)]
fn ensure_heap(
    p: &mut crate::CP<'_>,
    registers: &mut SchedulerRegisters,
    need: usize,
    live: usize,
) {
    if p.heap().words_left() < need {
        p.erts_garbage_collect(need, &mut registers.x_reg_array[..live]);
    }
}

/// Build a map from the key/value operands embedded by the loader.
// Port of erts/emulator/beam/beam_common.c:1864-1923 (erts_gc_new_map), OTP-29.1.1.
#[unsafe(no_mangle)]
pub extern "C" fn erts_gc_new_map(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    live: u64,
    n: u64,
    data: *const Term,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let registers = crate::proc_create::raw::registers_at(reg.cast());
    new_map(p, registers, reg, live as usize, n as usize, data)
}
const _: arinsal_beamasm::common::beam_jit_common_hpp::ErtsGcNewMapFn = erts_gc_new_map;

// Port of erts/emulator/beam/beam_common.c:1864-1923 (erts_gc_new_map), OTP-29.1.1.
fn new_map(
    p: &mut crate::CP<'_>,
    registers: &mut SchedulerRegisters,
    reg: *const Term,
    live: usize,
    n: usize,
    data: *const Term,
) -> Term {
    let pairs = n / 2;
    // Where erts builds an empty flatmap on ERTS_GLOBAL_LIT_EMPTY_TUPLE keys, the empty map is
    // the node's one literal (`docs/runtime/empty-map-literal.md`).
    if pairs == 0 {
        return erts_empty_map();
    }
    if pairs > MAP_SMALL_MAP_LIMIT {
        ensure_heap(p, registers, n, live);
        let start = p.heap().abi.htop;
        let stack = p.heap().abi.stop;
        // SAFETY: the heap-space check leaves n writable words at HTOP. The loader
        // supplied n operands and valid register indexes. Each pair is now a leaf cons.
        let leaves = unsafe {
            for i in 0..n {
                start.add(i).write(get_term(data, i, reg, stack).word());
            }
            p.heap_mut().abi.htop = start.add(n);
            std::slice::from_raw_parts(start.cast::<[Term; 2]>(), pairs)
        };
        let mut factory = HeapFactory::proc_init(p.heap_mut());
        // SAFETY: the leaves are committed young-heap conses, owned by the map's process.
        let map = unsafe {
            arinsal_term::raw::hashmap_from_array(leaves, false, &mut factory, &mut || {
                arinsal_erts_process::sched_random::erts_sched_local_random(0)
            })
            .expect("duplicates accepted")
        };
        factory.erts_factory_close();
        return map;
    }

    ensure_heap(p, registers, n + 4, live);
    let mut thp = p.heap().abi.htop;
    let stack = p.heap().abi.stop;
    // SAFETY: the checked heap tail holds the key tuple, map header and values.
    // Operand loads are from the live register file or the loader vector for this instruction.
    unsafe {
        let keys = make_boxed(thp);
        thp.write((pairs as u64) << 6);
        thp = thp.add(1);
        let mp = thp.add(pairs);
        mp.write(MAP_HEADER_FLATMAP);
        mp.add(1).write(pairs as u64);
        mp.add(2).write(keys.word());
        let mut mhp = mp.add(MAP_HEADER_FLATMAP_SZ);
        for i in 0..pairs {
            thp.write(get_term(data, 2 * i, reg, stack).word());
            thp = thp.add(1);
            mhp.write(get_term(data, 2 * i + 1, reg, stack).word());
            mhp = mhp.add(1);
        }
        p.heap_mut().abi.htop = mhp;
        make_boxed(mp)
    }
}

/// Build a flatmap with the literal key tuple embedded by the loader.
// Port of erts/emulator/beam/beam_common.c:1925-1957 (erts_gc_new_small_map_lit), OTP-29.1.1.
#[unsafe(no_mangle)]
pub extern "C" fn erts_gc_new_small_map_lit(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    keys_literal: Term,
    live: u64,
    data: *const Term,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let registers = crate::proc_create::raw::registers_at(reg.cast());
    let n = Tuple::try_from(keys_literal)
        .expect("loader supplied a literal key tuple")
        .arity();
    ensure_heap(p, registers, n + 4, live as usize);
    let mp = p.heap().abi.htop;
    let stack = p.heap().abi.stop;
    // SAFETY: the checked heap tail holds the map header and n values. The tuple is a literal
    // and survives GC, and the loader supplied one operand per tuple entry.
    unsafe {
        mp.write(MAP_HEADER_FLATMAP);
        mp.add(1).write(n as u64);
        mp.add(2).write(keys_literal.word());
        let mhp = mp.add(MAP_HEADER_FLATMAP_SZ);
        for i in 0..n {
            mhp.add(i).write(get_term(data, i, reg, stack).word());
        }
        p.heap_mut().abi.htop = mhp.add(n);
        make_boxed(mp)
    }
}

/// Beyond erts (docs/runtime/maps-in-place-update.md): whether `map` is the process's token
/// block, the one flatmap known to have a single live reference (`uniq_map`).
#[inline(always)]
fn linear_source(c_p: *mut ProcessHeader, map: Term) -> bool {
    crate::CP::bif_p(c_p).heap().abi.uniq_map == map.word()
}

/// Beyond erts: after the stock update of a linear update, its result is the token when it is
/// a flatmap block this call allocated. A stock update returns either its source (no value
/// changed) or a block it built on the heap, never another literal, so "not the source" is the
/// whole test for a fresh block. `source` is where the source is after the update: a collection
/// in it moves the source, and an unchanged result then differs from the word before it.
#[inline(always)]
fn linear_result(c_p: *mut ProcessHeader, source: Term, result: Term) {
    if result != source && result.is_flatmap() {
        crate::CP::bif_p(c_p).heap_mut().abi.uniq_map = result.word();
    }
}

// The owned updates below share one shape: the entry point compares the source with the token
// and tail-calls either the in-place store (which tail-calls the stock update when it may not
// write) or the stock update followed by `linear_result`. Neither path then saves registers
// for the other, so a source that is not the token costs the stock update plus the compare
// and the token store. The updates of a linear fun share the in-place stores
// ([`erts_maps_put_linear`] and the others below).

/// Beyond erts: `Map#{Key => Value}` (`put_map_assoc_owned` with one pair) on a source the
/// loader proved owned (`arinsal_beamops` `map_ownership`): [`maps_put_in_place`] when
/// the source is the token, else `erts_maps_put`.
#[unsafe(no_mangle)]
pub extern "C" fn erts_maps_put_owned(
    c_p: *mut ProcessHeader,
    key: Term,
    value: Term,
    map: Term,
) -> Term {
    if linear_source(c_p, map) {
        maps_put_in_place(c_p, key, value, map)
    } else {
        maps_put_copy(c_p, key, value, map)
    }
}
const _: arinsal_beamasm::common::beam_jit_common_hpp::ErtsMapsPutFn = erts_maps_put_owned;

/// Beyond erts: `erts_maps_put` on the token: stored in place when [`owned_flatmap_store_one`]
/// may, else the rest of `erts_maps_put` or, for a block it may not write, `erts_maps_put`.
#[inline(never)]
fn maps_put_in_place(c_p: *mut ProcessHeader, key: Term, value: Term, map: Term) -> Term {
    match owned_flatmap_store_one(&crate::CP::bif_p(c_p), map, key, value) {
        OwnedStore::Stored => map,
        OwnedStore::Missing => maps_put_absent(c_p, key, value, map),
        OwnedStore::Refused => maps_put_copy(c_p, key, value, map),
    }
}

/// `erts_maps_put` on the token flatmap for a key the in-place store's walk did not find:
/// the rest of `erts_maps_put` after its key search (the map grows). The new flatmap is the
/// token; a map that grew into a hashmap clears it, as the source block is dead.
// Port of erts/emulator/beam/erl_map.c:2163-2222 (erts_maps_put, "the map will grow"),
// OTP-29.1.1.
#[inline(always)]
fn maps_put_absent(c_p: *mut ProcessHeader, key: Term, value: Term, map: Term) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let Ok(arinsal_maps::CheckedMapKind::Flatmap(flat)) =
        arinsal_maps::checked_map(map).map(arinsal_maps::CheckedMap::kind)
    else {
        unreachable!("the in-place store searched a flatmap's keys");
    };
    // HAlloc: the young heap, else a heap fragment; erts_maps_put never fails to allocate.
    let mut heap = crate::ProcessHeapHandle(p.heap_mut());
    let result = flat.put_absent(key, value, &mut heap);
    p.heap_mut().abi.uniq_map = if result.is_flatmap() {
        result.word()
    } else {
        0
    };
    result
}

#[inline(never)]
fn maps_put_copy(c_p: *mut ProcessHeader, key: Term, value: Term, map: Term) -> Term {
    let result = crate::erl_map::erts_maps_put(c_p, key, value, map);
    linear_result(c_p, map, result);
    result
}

/// Beyond erts: `Map#{Key := Value}` (`put_map_exact_owned` with one pair) on a source the
/// loader proved owned: [`maps_update_in_place`] when the source is the token, else
/// `erts_maps_update`.
#[unsafe(no_mangle)]
pub extern "C" fn erts_maps_update_owned(
    c_p: *mut ProcessHeader,
    key: Term,
    value: Term,
    map: Term,
    result: *mut Term,
) -> i32 {
    if linear_source(c_p, map) {
        maps_update_in_place(c_p, key, value, map, result)
    } else {
        maps_update_copy(c_p, key, value, map, result)
    }
}
const _: arinsal_beamasm::common::beam_jit_common_hpp::ErtsMapsUpdateFn = erts_maps_update_owned;

/// Beyond erts: `erts_maps_update` on the token: stored in place when
/// [`owned_flatmap_store_one`] may, else `erts_maps_update`.
#[inline(never)]
fn maps_update_in_place(
    c_p: *mut ProcessHeader,
    key: Term,
    value: Term,
    map: Term,
    result: *mut Term,
) -> i32 {
    if owned_flatmap_store_one(&crate::CP::bif_p(c_p), map, key, value) == OwnedStore::Stored {
        crate::raw::beam_common_ffi::write_term(result, map);
        return 1;
    }
    maps_update_copy(c_p, key, value, map, result)
}

#[inline(never)]
fn maps_update_copy(
    c_p: *mut ProcessHeader,
    key: Term,
    value: Term,
    map: Term,
    result: *mut Term,
) -> i32 {
    if let Ok((updated, fresh)) = crate::erl_map::maps_update(c_p, key, value, map) {
        crate::raw::beam_common_ffi::write_term(result, updated);
        if fresh == Some(true) {
            crate::CP::bif_p(c_p).heap_mut().abi.uniq_map = updated.word();
        }
        1
    } else {
        0
    }
}

/// What an in-place store of one pair did.
#[derive(Clone, Copy, PartialEq, Eq)]
enum OwnedStore {
    /// The key was found and the value is stored.
    Stored,
    /// The map is a non-empty flatmap without the key: nothing was stored.
    Missing,
    /// The map is no flatmap, is empty, or may not be written: nothing was stored.
    Refused,
}

/// What the in-place walk of an owned update of several pairs found.
enum OwnedWalk<M> {
    /// Every key was found and the values are stored.
    Stored,
    /// A key is missing (the index of the first pair not found): nothing was stored.
    Missing(M),
    /// The map is no flatmap, is empty, has fewer keys than pairs, or may not be written:
    /// nothing was stored.
    Refused,
}

/// The block of a checked flatmap (its header word) and its keys, read as
/// `erts_maps_get` reads them (`flatmap_get_size`, `flatmap_get_keys`).
// Port of erts/emulator/beam/erl_map.c:189-217 (erts_maps_get: the flatmap branch),
// OTP-29.1.1.
#[inline(always)]
fn flatmap_block<'m>(map: Term) -> (*const u64, &'m [Term]) {
    // SAFETY: callers check the tag on a live boxed map: word one is its size, word two its
    // boxed tuple of that many keys, which nothing writes while the update runs.
    unsafe {
        let mp = map.raw_ptr();
        let n = mp.add(1).read() as usize;
        let keys = read_term(mp.cast(), 2).raw_ptr().add(1).cast::<Term>();
        (mp, std::slice::from_raw_parts(keys, n))
    }
}

/// The flatmap block of `map` (its header word, the keys) when `map` is a non-empty flatmap
/// with at least `pairs` keys that [`owned_flatmap_writable`] allows to be written with
/// `value(0..pairs)`.
#[inline(always)]
fn owned_flatmap_block<'m>(
    p: &crate::CP<'_>,
    map: Term,
    pairs: usize,
    value: impl Fn(usize) -> Term,
) -> Option<(*const u64, &'m [Term])> {
    if !map.is_flatmap() {
        return None;
    }
    let (mp, keys) = flatmap_block(map);
    let n = keys.len();
    // More pairs than keys: a key is missing, which the stock update handles in its one walk.
    // A flatmap has at most `MAP_SMALL_MAP_LIMIT` keys, so the pairs then fit the positions.
    if pairs == 0 || pairs > n || n > MAP_SMALL_MAP_LIMIT {
        return None;
    }
    if !owned_flatmap_writable(p, mp, n, pairs, value) {
        return None;
    }
    // The only literal an owned update meets is the empty map, which has no key to store into
    // (the proof's other origins are heap constructions).
    debug_assert!(!map.is_literal(), "an owned map store into a literal");
    Some((mp, keys))
}

/// Whether the flatmap block `mp` of `n` keys may be written with `value(0..pairs)`: the block
/// (header, size, keys pointer, values) lies within `[high_water, HTOP)`
/// ([`owned_flatmap_young`]), unless every new value is an immediate or a literal: either way
/// the store makes no pointer from an older object to a younger one.
// Port of erts/emulator/beam/jit/x86/instr_common.cpp (emit_update_record_in_place: the
// `all_safe` test, else `high_water <= ptr < HTOP`), OTP-29.1.1. erts tests `all_safe` on the
// operand types at emit time; here the values are read from the update's operand vector, so
// the heap test comes first and the values are tested only for a block outside it.
#[inline(always)]
fn owned_flatmap_writable(
    p: &crate::CP<'_>,
    mp: *const u64,
    n: usize,
    pairs: usize,
    value: impl Fn(usize) -> Term,
) -> bool {
    owned_flatmap_young(p, mp, n)
        || (0..pairs).all(|j| {
            let value = value(j);
            value.is_immed() || value.is_literal()
        })
}

/// Whether the flatmap block `mp` of `n` keys lies within `[high_water, HTOP)`, the part of the
/// young heap the next minor collection scans whole, so a store into it needs no barrier.
// Port of erts/emulator/beam/jit/x86/instr_common.cpp (emit_update_record_in_place:
// `high_water <= ptr < HTOP`), OTP-29.1.1.
#[inline(always)]
fn owned_flatmap_young(p: &crate::CP<'_>, mp: *const u64, n: usize) -> bool {
    let abi = &p.heap().abi;
    let block_end = mp as usize + 8 * (MAP_HEADER_FLATMAP_SZ + n);
    mp as usize >= abi.high_water as usize && block_end <= abi.htop as usize
}

/// Stores `value(j)` at the old key position `at[j]` of the flatmap block `mp`, which
/// [`owned_flatmap_writable`] allowed to be written. The positions are those an owned update's
/// key walk recorded: every entry of `at` is initialized and indexes one of the block's values.
#[inline(always)]
fn owned_flatmap_write(
    mp: *const u64,
    at: &[std::mem::MaybeUninit<u8>],
    value: impl Fn(usize) -> Term,
) {
    let values = mp.wrapping_add(MAP_HEADER_FLATMAP_SZ).cast_mut();
    for (j, at) in at.iter().enumerate() {
        // SAFETY: the walk that filled `at` wrote each entry with the index of a value of the
        // block, which may be written.
        unsafe { values.add(at.assume_init() as usize).write(value(j).word()) };
    }
}

/// The in-place exact update of an owned flatmap by `pairs` pairs: `erts_gc_update_map_exact`'s
/// one walk over the old keys against the next new key, recording where each key is instead of
/// copying; only when every key is found are the values stored. A missing key is the first new
/// key not found, which the stock update reports.
// Port of erts/emulator/beam/beam_common.c:2203-2344 (erts_gc_update_map_exact: one walk over
// the old keys, `EQ` against the next new key), OTP-29.1.1.
#[inline(always)]
fn owned_update_map_exact(
    p: &crate::CP<'_>,
    map: Term,
    pairs: usize,
    key: impl Fn(usize) -> Term,
    value: impl Fn(usize) -> Term,
) -> OwnedWalk<usize> {
    let Some((mp, keys)) = owned_flatmap_block(p, map, pairs, &value) else {
        return OwnedWalk::Refused;
    };
    let mut at = [std::mem::MaybeUninit::<u8>::uninit(); MAP_SMALL_MAP_LIMIT];
    let mut j = 0;
    let mut new_key = key(0);
    for (i, &old) in keys.iter().enumerate() {
        if old == new_key || (!both_immed(old, new_key) && exact_eq_cold(old, new_key)) {
            at[j].write(i as u8);
            j += 1;
            if j == pairs {
                owned_flatmap_write(mp, &at[..pairs], value);
                return OwnedWalk::Stored;
            }
            new_key = key(j);
        }
    }
    OwnedWalk::Missing(j)
}

/// The in-place store of one pair: the flatmap header is read as `erts_maps_get` reads it
/// (`flatmap_get_size`, `flatmap_get_keys`), the key is searched as it searches a flatmap (a
/// word compare for an immediate key, else `EQ`), and the value is stored where the key is
/// when the block may be written. The empty map (the one literal an owned update meets) is
/// refused: the stock update builds its one-key result.
// Port of erts/emulator/beam/erl_map.c (erts_maps_get: the flatmap key search) and
// erts/emulator/beam/jit/x86/instr_common.cpp (emit_update_record_in_place: the `all_safe`
// test, else `high_water <= ptr < HTOP`), OTP-29.1.1.
#[inline(always)]
fn owned_flatmap_store_one(p: &crate::CP<'_>, map: Term, key: Term, value: Term) -> OwnedStore {
    if !map.is_flatmap() {
        return OwnedStore::Refused;
    }
    let (mp, keys) = flatmap_block(map);
    if keys.is_empty() {
        return OwnedStore::Refused;
    }
    let found = if key.is_immed() {
        keys.iter().position(|&old| old == key)
    } else {
        keys.iter().position(|&old| exact_eq(old, key))
    };
    let Some(at) = found else {
        return OwnedStore::Missing;
    };
    // The test of [`owned_flatmap_writable`] for one value, which is at hand: an immediate
    // first, then the heap test, then a literal.
    if !(value.is_immed() || owned_flatmap_young(p, mp, keys.len()) || value.is_literal()) {
        return OwnedStore::Refused;
    }
    debug_assert!(!map.is_literal(), "an owned map store into a literal");
    owned_flatmap_write(mp, &[std::mem::MaybeUninit::new(at as u8)], |_| value);
    OwnedStore::Stored
}

/// `eq` of two keys that are not both immediates, out of the owned stores' key walk.
#[cold]
#[inline(never)]
fn exact_eq_cold(a: Term, b: Term) -> bool {
    exact_eq(a, b)
}

// Port of erts/emulator/beam/erl_term.h (is_both_immed), OTP-29.1.1.
#[inline(always)]
fn both_immed(a: Term, b: Term) -> bool {
    a.word() & b.word() & 3 == 3
}

/// The key and the value of pair `i` of the operand vector `data`.
#[inline(always)]
fn pair_operands(
    p: &crate::CP<'_>,
    data: *const Term,
    reg: *const Term,
) -> (
    impl Fn(usize) -> Term + use<>,
    impl Fn(usize) -> Term + use<>,
) {
    let stack = p.heap().abi.stop;
    (
        move |i| get_term(data, 2 * i, reg, stack),
        move |i| get_term(data, 2 * i + 1, reg, stack),
    )
}

/// Beyond erts: [`erts_gc_update_map_assoc`] for `put_map_assoc_owned`:
/// [`update_map_assoc_in_place`] when the source is the token, else the stock update.
#[unsafe(no_mangle)]
pub extern "C" fn erts_gc_update_map_assoc_owned(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    live: u64,
    n: u64,
    data: *const Term,
) -> Term {
    let map = read_term(reg, live as usize);
    if linear_source(c_p, map) {
        update_map_assoc_in_place(c_p, reg, live, n, data)
    } else {
        update_map_assoc_copy(c_p, reg, live, n, data)
    }
}
const _: arinsal_beamasm::common::beam_jit_common_hpp::ErtsGcUpdateMapAssocFn =
    erts_gc_update_map_assoc_owned;

/// Beyond erts: [`erts_gc_update_map_assoc`] on the token (`X[live]`): erts' merge of the
/// old keys with the new ones, which writes the values in place when every key is found and
/// the block may be written; see [`update_map_assoc`].
#[inline(never)]
fn update_map_assoc_in_place(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    live: u64,
    n: u64,
    data: *const Term,
) -> Term {
    update_map_assoc::<true>(c_p, reg, live, n, data)
}

#[inline(never)]
fn update_map_assoc_copy(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    live: u64,
    n: u64,
    data: *const Term,
) -> Term {
    let result = erts_gc_update_map_assoc(c_p, reg, live, n, data);
    // `X[live]` is a root of the update's collection: the source where it is now.
    linear_result(c_p, read_term(reg, live as usize), result);
    result
}

/// Beyond erts: [`erts_gc_update_map_exact`] for `put_map_exact_owned`:
/// [`update_map_exact_in_place`] when the source is the token, else the stock update,
/// which fails or raises on a missing key.
#[unsafe(no_mangle)]
pub extern "C" fn erts_gc_update_map_exact_owned(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    live: u64,
    n: u64,
    data: *const Term,
) -> Term {
    let map = read_term(reg, live as usize);
    if linear_source(c_p, map) {
        update_map_exact_in_place(c_p, reg, live, n, data)
    } else {
        update_map_exact_copy(c_p, reg, live, n, data)
    }
}
const _: arinsal_beamasm::common::beam_jit_common_hpp::ErtsGcUpdateMapExactFn =
    erts_gc_update_map_exact_owned;

/// Beyond erts: [`erts_gc_update_map_exact`] on the token (`X[live]`): its keys' walk
/// stores in place when every key is found and the block may be written.
#[inline(never)]
fn update_map_exact_in_place(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    live: u64,
    n: u64,
    data: *const Term,
) -> Term {
    let map = read_term(reg, live as usize);
    let mut p = crate::CP::bif_p(c_p);
    let (key, value) = pair_operands(&p, data, reg);
    match owned_update_map_exact(&p, map, n as usize / 2, &key, value) {
        OwnedWalk::Stored => map,
        // The stock update's walk ends with the same key missing.
        // Port of erts/emulator/beam/beam_common.c:2338-2343 (erts_gc_update_map_exact: the
        // walk ends with a key left), OTP-29.1.1.
        OwnedWalk::Missing(j) => set_map_error(&mut p, MapError::Badkey(key(j))),
        OwnedWalk::Refused => update_map_exact_copy(c_p, reg, live, n, data),
    }
}

#[inline(never)]
fn update_map_exact_copy(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    live: u64,
    n: u64,
    data: *const Term,
) -> Term {
    let result = erts_gc_update_map_exact(c_p, reg, live, n, data);
    if result != Term::NON_VALUE {
        // The source where a collection moved it, as in [`update_map_assoc_copy`].
        linear_result(c_p, read_term(reg, live as usize), result);
    }
    result
}

/// Beyond erts: `maps:put/3` for `call_maps_put_owned`, the direct call of
/// `call_light_bif_shared` (a traced export or save_calls calls the export, so the stock BIF):
/// stored in place when [`owned_flatmap_store_one`] may, else `maps_put_3`.
#[unsafe(no_mangle)]
pub extern "C" fn maps_put_3_owned(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    i: arinsal_term::ErtsCodePtr,
) -> Term {
    let map = crate::bif_table::bif_args::<3>(reg)[2];
    if linear_source(c_p, map) {
        maps_put_3_in_place(c_p, reg, i)
    } else {
        maps_put_3_copy(c_p, reg, i)
    }
}
const _: arinsal_spec::erl_bif_table::Bif = maps_put_3_owned;

#[inline(never)]
fn maps_put_3_in_place(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    i: arinsal_term::ErtsCodePtr,
) -> Term {
    let [key, value, map] = crate::bif_table::bif_args::<3>(reg);
    match owned_flatmap_store_one(&crate::CP::bif_p(c_p), map, key, value) {
        OwnedStore::Stored => map,
        OwnedStore::Missing => maps_put_absent(c_p, key, value, map),
        OwnedStore::Refused => maps_put_3_copy(c_p, reg, i),
    }
}

#[inline(never)]
fn maps_put_3_copy(c_p: *mut ProcessHeader, reg: *mut Term, i: arinsal_term::ErtsCodePtr) -> Term {
    let map = crate::bif_table::bif_args::<3>(reg)[2];
    let result = crate::natives::erl_map::maps_put_3(c_p, reg, i);
    if result != Term::NON_VALUE {
        linear_result(c_p, map, result);
    }
    result
}

/// Beyond erts: `maps:update/3` for `call_maps_update_owned`; see [`maps_put_3_owned`]. A
/// missing key takes `maps_update_3`, which raises `{badkey, Key}`.
#[unsafe(no_mangle)]
pub extern "C" fn maps_update_3_owned(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    i: arinsal_term::ErtsCodePtr,
) -> Term {
    let map = crate::bif_table::bif_args::<3>(reg)[2];
    if linear_source(c_p, map) {
        maps_update_3_in_place(c_p, reg, i)
    } else {
        maps_update_3_copy(c_p, reg, i)
    }
}
const _: arinsal_spec::erl_bif_table::Bif = maps_update_3_owned;

#[inline(never)]
fn maps_update_3_in_place(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    i: arinsal_term::ErtsCodePtr,
) -> Term {
    let [key, value, map] = crate::bif_table::bif_args::<3>(reg);
    if owned_flatmap_store_one(&crate::CP::bif_p(c_p), map, key, value) == OwnedStore::Stored {
        return map;
    }
    maps_update_3_copy(c_p, reg, i)
}

#[inline(never)]
fn maps_update_3_copy(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    i: arinsal_term::ErtsCodePtr,
) -> Term {
    let map = crate::bif_table::bif_args::<3>(reg)[2];
    let result = crate::natives::erl_map::maps_update_3(c_p, reg, i);
    if result != Term::NON_VALUE {
        linear_result(c_p, map, result);
    }
    result
}

// The updates of a linear fun that returns the map (docs/runtime/maps-in-place-update.md),
// entered from the shared fragments of the token path once the token test at the update did
// not refuse this activation: a source that is the token is updated in place (the fun was
// entered by the site whose checked copy made it); any other source takes the stock update,
// and a fresh result is checked against the fun's caller ([`linear_update_made`]). The
// caller operands are the word offset of the RA from c_p->stop and the fun's ErlFunEntry.

/// Beyond erts: `put_map_assoc_linear` with one pair; see above.
#[unsafe(no_mangle)]
pub extern "C" fn erts_maps_put_linear(
    c_p: *mut ProcessHeader,
    key: Term,
    value: Term,
    map: Term,
    caller: *const Term,
) -> Term {
    if linear_source(c_p, map) {
        return maps_put_in_place(c_p, key, value, map);
    }
    let result = crate::erl_map::maps_put(c_p, key, value, map);
    linear_made(c_p, map, result, caller);
    result
}
const _: arinsal_beamasm::common::beam_jit_common_hpp::ErtsMapsPutLinearFn = erts_maps_put_linear;

/// Beyond erts: `put_map_exact_linear` with one pair; see above.
#[unsafe(no_mangle)]
pub extern "C" fn erts_maps_update_linear(
    c_p: *mut ProcessHeader,
    key: Term,
    value: Term,
    map: Term,
    result: *mut Term,
    caller: *const Term,
) -> i32 {
    if linear_source(c_p, map) {
        maps_update_in_place(c_p, key, value, map, result)
    } else {
        maps_update_linear_copy(c_p, key, value, map, result, caller)
    }
}
const _: arinsal_beamasm::common::beam_jit_common_hpp::ErtsMapsUpdateLinearFn =
    erts_maps_update_linear;

#[inline(never)]
fn maps_update_linear_copy(
    c_p: *mut ProcessHeader,
    key: Term,
    value: Term,
    map: Term,
    result: *mut Term,
    caller: *const Term,
) -> i32 {
    if let Ok((updated, fresh)) = crate::erl_map::maps_update(c_p, key, value, map) {
        crate::raw::beam_common_ffi::write_term(result, updated);
        if let Some(flatmap) = fresh {
            linear_update_made(c_p, updated, flatmap, caller);
        }
        1
    } else {
        0
    }
}

/// Beyond erts: `put_map_assoc_linear` with several pairs (the source in `X[live]`, which a
/// collection of the stock update moves); its update vector of `n` words is followed by the
/// caller operands.
#[unsafe(no_mangle)]
pub extern "C" fn erts_gc_update_map_assoc_linear(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    live: u64,
    n: u64,
    data: *const Term,
) -> Term {
    if linear_source(c_p, read_term(reg, live as usize)) {
        return update_map_assoc_in_place(c_p, reg, live, n, data);
    }
    let result = erts_gc_update_map_assoc(c_p, reg, live, n, data);
    linear_made(
        c_p,
        read_term(reg, live as usize),
        result,
        data.wrapping_add(n as usize),
    );
    result
}
const _: arinsal_beamasm::common::beam_jit_common_hpp::ErtsGcUpdateMapAssocFn =
    erts_gc_update_map_assoc_linear;

/// Beyond erts: `put_map_exact_linear` with several pairs, or a guard's; see
/// [`erts_gc_update_map_assoc_linear`].
#[unsafe(no_mangle)]
pub extern "C" fn erts_gc_update_map_exact_linear(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    live: u64,
    n: u64,
    data: *const Term,
) -> Term {
    if linear_source(c_p, read_term(reg, live as usize)) {
        return update_map_exact_in_place(c_p, reg, live, n, data);
    }
    let result = erts_gc_update_map_exact(c_p, reg, live, n, data);
    linear_made(
        c_p,
        read_term(reg, live as usize),
        result,
        data.wrapping_add(n as usize),
    );
    result
}
const _: arinsal_beamasm::common::beam_jit_common_hpp::ErtsGcUpdateMapExactFn =
    erts_gc_update_map_exact_linear;

/// Beyond erts: `maps:put/3` for `call_maps_put_linear`, the direct call of
/// `call_light_bif_shared` (a traced export or save_calls calls the export, so the stock BIF,
/// and the token is not touched), with the caller operands in its fifth argument
/// (`beam_jit_common_hpp::LinearBif`); see above.
#[unsafe(no_mangle)]
pub extern "C" fn maps_put_3_linear(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    i: arinsal_term::ErtsCodePtr,
    _bif: usize,
    caller: *const Term,
) -> Term {
    let map = crate::bif_table::bif_args::<3>(reg)[2];
    if linear_source(c_p, map) {
        return maps_put_3_in_place(c_p, reg, i);
    }
    let result = crate::natives::erl_map::maps_put_3(c_p, reg, i);
    linear_made(c_p, map, result, caller);
    result
}
const _: arinsal_beamasm::common::beam_jit_common_hpp::LinearBif = maps_put_3_linear;

/// Beyond erts: `maps:update/3` for `call_maps_update_linear`; see [`maps_put_3_linear`].
#[unsafe(no_mangle)]
pub extern "C" fn maps_update_3_linear(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    i: arinsal_term::ErtsCodePtr,
    _bif: usize,
    caller: *const Term,
) -> Term {
    let map = crate::bif_table::bif_args::<3>(reg)[2];
    if linear_source(c_p, map) {
        return maps_update_3_in_place(c_p, reg, i);
    }
    let result = crate::natives::erl_map::maps_update_3(c_p, reg, i);
    linear_made(c_p, map, result, caller);
    result
}
const _: arinsal_beamasm::common::beam_jit_common_hpp::LinearBif = maps_update_3_linear;

/// Beyond erts: after the stock update of a linear fun's source that was not the token. A
/// result that is the source (no value changed), or a failure, decides nothing; a fresh block
/// is checked against the fun's caller.
#[inline(always)]
fn linear_made(c_p: *mut ProcessHeader, source: Term, result: Term, caller: *const Term) {
    if result != source && result != Term::NON_VALUE {
        linear_update_made(c_p, result, result.is_flatmap(), caller);
    }
}

/// Beyond erts: the caller check of a linear fun's fresh copy. The copy becomes the token only
/// when it is a flatmap and the fun returns to a threading site whose fun slot in the caller's
/// frame holds a fun of this very lambda. Else the token word takes the fun's return address:
/// the next updates of this activation take the stock update at their token test, until the
/// next clear.
///
/// The emitter knows the frame's return-address offset at the update. Indexing the saved
/// stack pointer also works when the stock update has moved the stack during GC.
#[inline(always)]
fn linear_update_made(c_p: *mut ProcessHeader, copy: Term, flatmap: bool, caller: *const Term) {
    let p = &mut crate::CP::bif_p(c_p);
    let offset = read_term(caller, 0).word() as usize;
    let slot_base = p.heap().abi.stop.cast::<Term>();
    let ra = read_term(slot_base, offset).word() as usize;
    let abi = &mut p.heap_mut().abi;
    if !flatmap {
        abi.uniq_map = ra as u64;
        return;
    }
    let lambda = read_term(caller, 1).word();
    let y = slot_base.wrapping_add(offset + 1);
    let [accepted, refused] = &abi.map_callers;
    let threading = if accepted.ra == ra && accepted.lambda == lambda {
        linear_caller_matches(y, accepted.slot, lambda)
    } else if refused.ra == ra && refused.lambda == lambda {
        linear_caller_matches(y, refused.slot, lambda)
    } else {
        lookup_linear_caller(abi, ra, y, lambda)
    };
    abi.uniq_map = if threading { copy.word() } else { ra as u64 };
}

#[inline(always)]
fn linear_caller_matches(y: *const Term, slot: u16, lambda: u64) -> bool {
    fun_entry(read_term(y, usize::from(slot))).addr() as u64 == lambda
}

/// The module table owns the slot. The live caller frame still decides whether it matches.
#[inline(never)]
fn lookup_linear_caller(abi: &mut ProcessHeader, ra: usize, y: *const Term, lambda: u64) -> bool {
    let Some(slot) = crate::beam_ranges::erts_linear_site(ra) else {
        return false;
    };
    let accepted = linear_caller_matches(y, slot, lambda);
    abi.map_callers[usize::from(!accepted)] =
        arinsal_term::erl_process_h::LinearMapSite { ra, lambda, slot };
    accepted
}

/// The `ErlFunEntry *` (or, for an external fun, `Export *`) of the fun a site called: word
/// one of its fun thing.
#[inline(always)]
fn fun_entry(fun: Term) -> *const () {
    debug_assert!(
        fun.fun_arity().is_some(),
        "a site's slot holds the fun it called"
    );
    // SAFETY: the slot holds the fun the site called, a boxed fun thing whose word one is its
    // `ErlFunEntry *` or `Export *`.
    read_term(unsafe { fun.raw_ptr() }.cast(), 1).word() as *const ()
}

/// Apply an associative map update from an embedded key/value vector.
// Port of erts/emulator/beam/beam_common.c:1960-2192 (erts_gc_update_map_assoc), OTP-29.1.1.
#[unsafe(no_mangle)]
pub extern "C" fn erts_gc_update_map_assoc(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    live: u64,
    n: u64,
    data: *const Term,
) -> Term {
    update_map_assoc::<false>(c_p, reg, live, n, data)
}
const _: arinsal_beamasm::common::beam_jit_common_hpp::ErtsGcUpdateMapAssocFn =
    erts_gc_update_map_assoc;

/// [`erts_gc_update_map_assoc`]; with `TOKEN` (beyond erts) on the token flatmap, whose
/// merge first only compares: while every new key met is among the old keys it records where,
/// and when all are found it stores the values in the block, if the block may be written. At
/// the first new key the map lacks, the merge copies the old keys and values it passed, with
/// the found keys' new values, and goes on as erts' from there; its fresh flatmap is the
/// token. So no key is compared twice, and a block that may not be written is copied by the
/// whole stock merge.
// Port of erts/emulator/beam/beam_common.c:1960-2192 (erts_gc_update_map_assoc), OTP-29.1.1.
#[inline(always)]
fn update_map_assoc<const TOKEN: bool>(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    live: u64,
    n: u64,
    data: *const Term,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let registers = crate::proc_create::raw::registers_at(reg.cast());
    let live = live as usize;
    let n = n as usize;
    let num_updates = n / 2;
    let mut map = registers.x_reg_array[live];
    if !map.is_flatmap() {
        debug_assert!(map.is_hashmap_head());
        let stack = p.heap().abi.stop;
        let mut heap = ProcessHeapHandle(p.heap_mut());
        for i in 0..num_updates {
            let key = get_term(data, 2 * i, reg, stack);
            let value = get_term(data, 2 * i + 1, reg, stack);
            // SAFETY: the associative instruction receives a map. The branch and all
            // prior insertions select a live HAMT head.
            map = unsafe { erts_hashmap_insert(map, key, value, false, &mut heap) };
        }
        return map;
    }

    // SAFETY: the flatmap tag establishes a live map and the size field is in word one.
    let mut num_old = unsafe { map.raw_ptr().add(1).read() as usize };
    if num_old == 0 {
        return new_map(p, registers, reg, live, n, data);
    }
    // Beyond erts: the merge on the token, comparing only, up to the first new key the map
    // lacks (`walked` old keys passed, `found` pairs found among them at the positions `at`).
    let mut walked = 0;
    let mut found = 0;
    let mut at = [std::mem::MaybeUninit::<u8>::uninit(); MAP_SMALL_MAP_LIMIT];
    // The next new key: the stock update reads it after its collection, as erts does.
    let mut new_key = if TOKEN {
        get_term(data, 0, reg, p.heap().abi.stop)
    } else {
        Term::NON_VALUE
    };
    if TOKEN {
        let stack = p.heap().abi.stop;
        let (mp, keys) = flatmap_block(map);
        while walked < keys.len() {
            let key = keys[walked];
            let order = if key == new_key {
                0
            } else {
                flatmap_key_cmp(key, new_key)
            };
            if order > 0 {
                break;
            }
            if order == 0 {
                at[found].write(walked as u8);
                found += 1;
                if found == num_updates {
                    let value = |j| get_term(data, 2 * j + 1, reg, stack);
                    if owned_flatmap_writable(p, mp, num_old, found, value) {
                        owned_flatmap_write(mp, &at[..found], value);
                        return map;
                    }
                    // The block may not be written: the stock update copies it.
                    return update_map_assoc_copy(c_p, reg, live as u64, n as u64, data);
                }
                new_key = get_term(data, 2 * found, reg, stack);
            }
            walked += 1;
        }
    }
    let need = 2 * (num_old + num_updates) + 1 + MAP_HEADER_FLATMAP_SZ;
    if p.heap().words_left() < need {
        p.erts_garbage_collect(need, &mut registers.x_reg_array[..=live]);
        map = registers.x_reg_array[live];
        if TOKEN {
            // The collection moved a key a register holds.
            new_key = get_term(data, 2 * found, reg, p.heap().abi.stop);
        }
    }

    let mp = p.heap().abi.htop;
    let stack = p.heap().abi.stop;
    // SAFETY: the checked heap tail holds the pessimistic layout. The old map and the
    // register operands are live after GC. No collection occurs before the finished
    // cursors are committed, and the loader supplied a nonempty sorted update vector.
    unsafe {
        let old_mp = map.raw_ptr();
        let res = make_boxed(mp);
        mp.write(MAP_HEADER_FLATMAP);
        let mut hp = mp.add(MAP_HEADER_FLATMAP_SZ);
        let tuple = hp.add(num_old + num_updates);
        mp.add(2).write(make_boxed(tuple).word());
        let mut kp = tuple.add(1);
        let mut old_vals = old_mp.add(MAP_HEADER_FLATMAP_SZ);
        let mut old_keys = read_term(old_mp.cast(), 2).raw_ptr().add(1).cast::<Term>();
        let mut changed_keys = false;
        let mut changed_values = false;
        // Beyond erts: the old keys and values the merge on the token passed, with the new
        // values of the pairs found among them. A new key follows, so the keys change and
        // whether a value changed is never asked.
        for k in 0..walked {
            kp.add(k).write(old_keys.add(k).read().word());
            hp.add(k).write(old_vals.add(k).read());
        }
        for (j, at) in at.iter().take(found).enumerate() {
            hp.add(at.assume_init() as usize)
                .write(get_term(data, 2 * j + 1, reg, stack).word());
        }
        // The merge stopped at an old key above the next new key, which goes in there.
        let stopped = TOKEN && walked < num_old;
        kp = kp.add(walked);
        hp = hp.add(walked);
        old_keys = old_keys.add(walked);
        old_vals = old_vals.add(walked);
        num_old -= walked;
        let mut next = 2 * found;
        let mut left = num_updates - found;
        if !TOKEN {
            new_key = get_term(data, next, reg, stack);
        }
        'merge: {
            if TOKEN && stopped {
                hp.write(get_term(data, next + 1, reg, stack).word());
                kp.write(new_key.word());
                changed_keys = true;
                kp = kp.add(1);
                hp = hp.add(1);
                left -= 1;
                if left == 0 {
                    break 'merge;
                }
                next += 2;
                new_key = get_term(data, next, reg, stack);
            }
            while num_old > 0 {
                let key = old_keys.read();
                let order = if key == new_key {
                    0
                } else {
                    flatmap_key_cmp(key, new_key)
                };
                if order < 0 {
                    kp.write(key.word());
                    hp.write(old_vals.read());
                    kp = kp.add(1);
                    hp = hp.add(1);
                    old_keys = old_keys.add(1);
                    old_vals = old_vals.add(1);
                    num_old -= 1;
                } else {
                    let value = get_term(data, next + 1, reg, stack);
                    hp.write(value.word());
                    if order > 0 {
                        kp.write(new_key.word());
                        changed_keys = true;
                    } else {
                        if old_vals.read() != value.word() {
                            changed_values = true;
                        }
                        kp.write(key.word());
                        old_keys = old_keys.add(1);
                        old_vals = old_vals.add(1);
                        num_old -= 1;
                    }
                    kp = kp.add(1);
                    hp = hp.add(1);
                    left -= 1;
                    if left == 0 {
                        break;
                    }
                    next += 2;
                    new_key = get_term(data, next, reg, stack);
                }
                if num_old == 0 {
                    break;
                }
            }
        }
        if left > 0 {
            for i in 0..left {
                kp.write(get_term(data, next + 2 * i, reg, stack).word());
                hp.write(get_term(data, next + 2 * i + 1, reg, stack).word());
                kp = kp.add(1);
                hp = hp.add(1);
            }
        } else if !changed_keys && !changed_values {
            return map;
        } else if !changed_keys {
            mp.add(1).write(old_mp.add(1).read());
            mp.add(2).write(old_mp.add(2).read());
            for i in 0..num_old {
                hp.write(old_vals.add(i).read());
                hp = hp.add(1);
            }
            p.heap_mut().abi.htop = hp;
            if TOKEN {
                p.heap_mut().abi.uniq_map = res.word();
            }
            return res;
        } else {
            for i in 0..num_old {
                kp.write(old_keys.add(i).read().word());
                hp.write(old_vals.add(i).read());
                kp = kp.add(1);
                hp = hp.add(1);
            }
        }

        let gap = tuple.offset_from_unsigned(hp);
        if gap > 0 {
            hp.write(((gap as u64 - 1) << 6) | POS_BIG_SUBTAG);
        }
        let size = hp.offset_from_unsigned(mp.add(MAP_HEADER_FLATMAP_SZ));
        mp.add(1).write(size as u64);
        tuple.write((size as u64) << 6);
        p.heap_mut().abi.htop = kp;
        if size > MAP_SMALL_MAP_LIMIT {
            let keys = std::slice::from_raw_parts(tuple.add(1).cast::<Term>(), size);
            let values =
                std::slice::from_raw_parts(mp.add(MAP_HEADER_FLATMAP_SZ).cast::<Term>(), size);
            let mut factory = HeapFactory::proc_init(p.heap_mut());
            let map = arinsal_term::hashmap_from_ks_and_vs_with_random(
                keys,
                values,
                &mut factory,
                &mut || arinsal_erts_process::sched_random::erts_sched_local_random(0),
            );
            factory.erts_factory_close();
            if TOKEN {
                // The token block grew into a hashmap: no flatmap is the token.
                p.heap_mut().abi.uniq_map = 0;
            }
            return map;
        }
        if TOKEN {
            p.heap_mut().abi.uniq_map = res.word();
        }
        res
    }
}

/// Apply an exact map update from an embedded key/value vector.
// Port of erts/emulator/beam/beam_common.c:2203-2344 (erts_gc_update_map_exact), OTP-29.1.1.
#[unsafe(no_mangle)]
pub extern "C" fn erts_gc_update_map_exact(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    live: u64,
    n: u64,
    data: *const Term,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let registers = crate::proc_create::raw::registers_at(reg.cast());
    let live = live as usize;
    let mut left = n as usize / 2;
    let mut map = registers.x_reg_array[live];
    if !map.is_flatmap() {
        if !map.is_hashmap_head() {
            return set_map_error(p, MapError::Badmap(map));
        }
        let stack = p.heap().abi.stop;
        let mut heap = ProcessHeapHandle(p.heap_mut());
        for i in 0..left {
            let key = get_term(data, 2 * i, reg, stack);
            let value = get_term(data, 2 * i + 1, reg, stack);
            // SAFETY: we checked the HAMT head tag, and a successful update preserves it.
            map = unsafe { erts_hashmap_insert(map, key, value, true, &mut heap) };
            if map.is_non_value() {
                return set_map_error(p, MapError::Badkey(key));
            }
        }
        return map;
    }

    // SAFETY: the flatmap tag establishes a live map and the size field is in word one.
    let num_old = unsafe { map.raw_ptr().add(1).read() as usize };
    if num_old == 0 {
        let key = get_term(data, 0, reg, p.heap().abi.stop);
        return set_map_error(p, MapError::Badkey(key));
    }
    let need = num_old + MAP_HEADER_FLATMAP_SZ;
    if p.heap().words_left() < need {
        p.erts_garbage_collect(need, &mut registers.x_reg_array[..=live]);
        map = registers.x_reg_array[live];
    }

    let mp = p.heap().abi.htop;
    let stack = p.heap().abi.stop;
    // SAFETY: the checked heap tail holds the complete flatmap header and values. The GC
    // rooted the original map and live operands, and none of these writes can trigger GC.
    unsafe {
        let old_mp = map.raw_ptr();
        let keys = read_term(old_mp.cast(), 2);
        let old_keys = keys.raw_ptr().add(1).cast::<Term>();
        let old_vals = old_mp.add(MAP_HEADER_FLATMAP_SZ);
        mp.write(MAP_HEADER_FLATMAP);
        mp.add(1).write(num_old as u64);
        mp.add(2).write(keys.word());
        let hp = mp.add(MAP_HEADER_FLATMAP_SZ);
        let mut next = 0;
        let mut new_key = get_term(data, next, reg, stack);
        let mut changed = false;
        for i in 0..num_old {
            let old_value = old_vals.add(i).read();
            if !exact_eq(old_keys.add(i).read(), new_key) {
                hp.add(i).write(old_value);
            } else {
                let value = get_term(data, next + 1, reg, stack);
                hp.add(i).write(value.word());
                if value.word() != old_value {
                    changed = true;
                }
                left -= 1;
                if left == 0 {
                    if !changed {
                        return map;
                    }
                    for j in i + 1..num_old {
                        hp.add(j).write(old_vals.add(j).read());
                    }
                    p.heap_mut().abi.htop = hp.add(num_old);
                    return make_boxed(mp);
                }
                next += 2;
                new_key = get_term(data, next, reg, stack);
            }
        }
        set_map_error(p, MapError::Badkey(new_key))
    }
}
const _: arinsal_beamasm::common::beam_jit_common_hpp::ErtsGcUpdateMapExactFn =
    erts_gc_update_map_exact;
