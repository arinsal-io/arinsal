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

/// Beyond erts: `Map#{Key => Value}` (`put_map_assoc_owned` with one pair) on a source the
/// loader proved owned (`arinsal_beamops` `map_ownership`): stored in place when
/// [`owned_flatmap_store`] may, else `erts_maps_put`.
#[unsafe(no_mangle)]
pub extern "C" fn erts_maps_put_owned(
    c_p: *mut ProcessHeader,
    key: Term,
    value: Term,
    map: Term,
) -> Term {
    if owned_flatmap_store(&crate::CP::bif_p(c_p), map, 1, |_| key, |_| value) {
        return map;
    }
    crate::erl_map::erts_maps_put(c_p, key, value, map)
}
const _: arinsal_beamasm::common::beam_jit_common_hpp::ErtsMapsPutFn = erts_maps_put_owned;

/// Beyond erts: `Map#{Key := Value}` (`put_map_exact_owned` with one pair) on a source the
/// loader proved owned: stored in place when [`owned_flatmap_store`] may, else
/// `erts_maps_update`.
#[unsafe(no_mangle)]
pub extern "C" fn erts_maps_update_owned(
    c_p: *mut ProcessHeader,
    key: Term,
    value: Term,
    map: Term,
    result: *mut Term,
) -> i32 {
    if owned_flatmap_store(&crate::CP::bif_p(c_p), map, 1, |_| key, |_| value) {
        crate::raw::beam_common_ffi::write_term(result, map);
        return 1;
    }
    crate::erl_map::erts_maps_update(c_p, key, value, map, result)
}
const _: arinsal_beamasm::common::beam_jit_common_hpp::ErtsMapsUpdateFn = erts_maps_update_owned;

/// The in-place update of an owned flatmap by `pairs` pairs (keys in the order `map_key_sort`
/// gives them, which is the order of the flatmap's keys). One guard for the map: a flatmap,
/// and unless every new value is an immediate or a literal, a block (header, size, keys
/// pointer, values) within `[high_water, HTOP)`, the part of the young heap the next minor
/// collection scans whole, so the store makes no pointer from an older object to a younger
/// one. Then one key search per pair, every key found before any value is stored. `false`
/// when the map cannot be written or misses a key; nothing was stored then.
// Port of erts/emulator/beam/jit/x86/instr_common.cpp (emit_update_record_in_place: the
// `all_safe` test, then `high_water <= ptr < HTOP`) and erl_map.c (erts_maps_update, the
// flatmap key search), OTP-29.1.1. erts tests `all_safe` on the operand types at emit time;
// here it is tested on the values stored.
#[inline(always)]
fn owned_flatmap_store(
    p: &crate::CP<'_>,
    map: Term,
    pairs: usize,
    key: impl Fn(usize) -> Term,
    value: impl Fn(usize) -> Term,
) -> bool {
    if !map.is_flatmap() {
        return false;
    }
    let all_safe = (0..pairs).all(|i| {
        let value = value(i);
        value.is_immed() || value.is_literal()
    });
    // SAFETY: the flatmap tag establishes a live boxed map: word one is its size, word two its
    // boxed tuple of that many keys, which nothing writes while the update runs.
    let (mp, keys) = unsafe {
        let mp = map.raw_ptr();
        let n = mp.add(1).read() as usize;
        let keys = read_term(mp.cast(), 2).raw_ptr().add(1).cast::<Term>();
        (mp, std::slice::from_raw_parts(keys, n))
    };
    let n = keys.len();
    if !all_safe {
        let abi = &p.heap().abi;
        let block_end = mp as usize + 8 * (MAP_HEADER_FLATMAP_SZ + n);
        if (mp as usize) < abi.high_water as usize || block_end > abi.htop as usize {
            return false;
        }
    }
    let mut slots = [0usize; MAP_SMALL_MAP_LIMIT];
    let mut from = 0;
    for (i, slot) in slots.iter_mut().enumerate().take(pairs) {
        let key = key(i);
        let Some(found) = (from..n).find(|&k| exact_eq(keys[k], key)) else {
            return false;
        };
        from = found + 1;
        *slot = found;
    }
    // The only literal an owned update meets is the empty map, which has no key to store into
    // (the proof's other origins are heap constructions).
    debug_assert!(!map.is_literal(), "an owned map store into a literal");
    for (i, &slot) in slots.iter().enumerate().take(pairs) {
        // SAFETY: each slot indexes one of the `n` values of the flatmap block of `map`,
        // which the guard above allows to be written.
        unsafe {
            mp.add(MAP_HEADER_FLATMAP_SZ + slot)
                .cast_mut()
                .write(value(i).word());
        }
    }
    true
}

/// [`owned_flatmap_store`] of the `n / 2` pairs of the operand vector `data`.
fn owned_flatmap_update(
    p: &crate::CP<'_>,
    map: Term,
    n: usize,
    data: *const Term,
    reg: *const Term,
) -> bool {
    let stack = p.heap().abi.stop;
    owned_flatmap_store(
        p,
        map,
        n / 2,
        |i| get_term(data, 2 * i, reg, stack),
        |i| get_term(data, 2 * i + 1, reg, stack),
    )
}

/// Beyond erts: [`erts_gc_update_map_assoc`] for `put_map_assoc_owned`: stored in place when
/// [`owned_flatmap_store`] may, else the stock update.
#[unsafe(no_mangle)]
pub extern "C" fn erts_gc_update_map_assoc_owned(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    live: u64,
    n: u64,
    data: *const Term,
) -> Term {
    let map = read_term(reg, live as usize);
    if owned_flatmap_update(&crate::CP::bif_p(c_p), map, n as usize, data, reg) {
        return map;
    }
    erts_gc_update_map_assoc(c_p, reg, live, n, data)
}
const _: arinsal_beamasm::common::beam_jit_common_hpp::ErtsGcUpdateMapAssocFn =
    erts_gc_update_map_assoc_owned;

/// Beyond erts: [`erts_gc_update_map_exact`] for `put_map_exact_owned`: stored in place when
/// [`owned_flatmap_store`] may, else the stock update, which fails or raises on a missing key.
#[unsafe(no_mangle)]
pub extern "C" fn erts_gc_update_map_exact_owned(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    live: u64,
    n: u64,
    data: *const Term,
) -> Term {
    let map = read_term(reg, live as usize);
    if owned_flatmap_update(&crate::CP::bif_p(c_p), map, n as usize, data, reg) {
        return map;
    }
    erts_gc_update_map_exact(c_p, reg, live, n, data)
}
const _: arinsal_beamasm::common::beam_jit_common_hpp::ErtsGcUpdateMapExactFn =
    erts_gc_update_map_exact_owned;

/// Beyond erts: `maps:put/3` for `call_maps_put_owned`, the direct call of
/// `call_light_bif_shared` (a traced export or save_calls calls the export, so the stock BIF):
/// stored in place when [`owned_flatmap_store`] may, else `maps_put_3`.
#[unsafe(no_mangle)]
pub extern "C" fn maps_put_3_owned(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    i: arinsal_term::ErtsCodePtr,
) -> Term {
    let [key, value, map] = crate::bif_table::bif_args::<3>(reg);
    if owned_flatmap_store(&crate::CP::bif_p(c_p), map, 1, |_| key, |_| value) {
        return map;
    }
    crate::natives::erl_map::maps_put_3(c_p, reg, i)
}
const _: arinsal_spec::erl_bif_table::Bif = maps_put_3_owned;

/// Beyond erts: `maps:update/3` for `call_maps_update_owned`; see [`maps_put_3_owned`]. A
/// missing key takes `maps_update_3`, which raises `{badkey, Key}`.
#[unsafe(no_mangle)]
pub extern "C" fn maps_update_3_owned(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    i: arinsal_term::ErtsCodePtr,
) -> Term {
    let [key, value, map] = crate::bif_table::bif_args::<3>(reg);
    if owned_flatmap_store(&crate::CP::bif_p(c_p), map, 1, |_| key, |_| value) {
        return map;
    }
    crate::natives::erl_map::maps_update_3(c_p, reg, i)
}
const _: arinsal_spec::erl_bif_table::Bif = maps_update_3_owned;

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
    let need = 2 * (num_old + num_updates) + 1 + MAP_HEADER_FLATMAP_SZ;
    if p.heap().words_left() < need {
        p.erts_garbage_collect(need, &mut registers.x_reg_array[..=live]);
        map = registers.x_reg_array[live];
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
        let mut next = 0;
        let mut new_key = get_term(data, next, reg, stack);
        let mut left = num_updates;
        let mut changed_keys = false;
        let mut changed_values = false;
        loop {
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
            return map;
        }
        res
    }
}
const _: arinsal_beamasm::common::beam_jit_common_hpp::ErtsGcUpdateMapAssocFn =
    erts_gc_update_map_assoc;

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
