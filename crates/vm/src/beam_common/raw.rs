//! Port of erts/emulator/beam/beam_common.c (native map instructions), OTP-29.1.1.

use super::{raw, set_map_error, term};
use crate::{Process, ProcessHeapHandle};
use arinsal_beamasm::{ProcessHeader, SchedulerRegisters};
use arinsal_maps::{MapError, erts_hashmap_insert, flatmap_key_cmp};
use arinsal_term::{HeapFactory, Term, exact_eq, global_empty_tuple, raw::Tuple};
use std::cmp::Ordering;

const MAP_SMALL_MAP_LIMIT: usize = 32;
const MAP_HEADER_FLATMAP: u64 = 0x12c;
const MAP_HEADER_FLATMAP_SZ: usize = 3;
const POS_BIG_SUBTAG: u64 = 0x08;

// Port of erts/emulator/beam/beam_common.c:1844-1860 (GET_TERM), OTP-29.1.1.
#[inline(always)]
fn get_term(data: *const u64, index: usize, reg: *const u64, stack: *const u64) -> u64 {
    use crate::raw::beam_common_ffi::read_word;

    let descriptor = read_word(data, index);
    match descriptor & 0x0f {
        0x03 => read_word(reg, (descriptor >> 4) as usize),
        0x07 => read_word(stack, (descriptor >> 4) as usize),
        _ => descriptor,
    }
}

// Port of erts/emulator/beam/beam_common.c:1888-1890 (HeapWordsLeft and GC), OTP-29.1.1.
#[inline(always)]
fn ensure_heap(
    process: &mut Process,
    registers: &mut SchedulerRegisters,
    need: usize,
    live: usize,
) {
    if process.heap.words_left() < need {
        process.ensure_objv(need, &mut registers.x_reg_array[..live]);
    }
}

/// Build a map from the key/value operands embedded by the loader.
// Port of erts/emulator/beam/beam_common.c:1864-1923 (erts_gc_new_map), OTP-29.1.1.
#[unsafe(no_mangle)]
pub extern "C" fn erts_gc_new_map(
    c_p: *mut ProcessHeader,
    reg: *mut u64,
    live: u64,
    n: u64,
    data: *const u64,
) -> u64 {
    let (process, registers) = crate::native_hooks::enter_runtime_reg(c_p, reg)
        .expect("generated new_map has live process and registers");
    new_map(process, registers, reg, live as usize, n as usize, data)
}

// Port of erts/emulator/beam/beam_common.c:1864-1923 (erts_gc_new_map), OTP-29.1.1.
fn new_map(
    process: &mut Process,
    registers: &mut SchedulerRegisters,
    reg: *const u64,
    live: usize,
    n: usize,
    data: *const u64,
) -> u64 {
    let pairs = n / 2;
    if pairs > MAP_SMALL_MAP_LIMIT {
        ensure_heap(process, registers, n, live);
        let start = process.heap.abi.htop;
        let stack = process.heap.abi.stop;
        // SAFETY: the heap-space check leaves n writable words at HTOP. The loader
        // supplied n operands and valid register indexes. Each pair is now a leaf cons.
        let leaves = unsafe {
            for i in 0..n {
                start.add(i).write(get_term(data, i, reg, stack));
            }
            process.heap.abi.htop = start.add(n);
            std::slice::from_raw_parts(start.cast::<[Term; 2]>(), pairs)
        };
        let mut factory = HeapFactory::proc_init(&mut process.heap);
        let mut heap = factory.open(&mut process.heap);
        // SAFETY: the leaves are committed young-heap conses, owned by the map's process.
        let map = unsafe {
            arinsal_term::raw::hashmap_from_array(leaves, &mut heap, &mut || {
                arinsal_erts_process::sched_random::erts_sched_local_random(0)
            })
        };
        factory.park(heap);
        factory.close(&mut process.heap);
        return raw(map);
    }

    ensure_heap(process, registers, n + 4, live);
    let mut thp = process.heap.abi.htop;
    let stack = process.heap.abi.stop;
    // SAFETY: the checked heap tail holds the key tuple (unless empty), map header and values.
    // Operand loads are from the live register file or the loader vector for this instruction.
    unsafe {
        let keys = if pairs == 0 {
            raw(global_empty_tuple())
        } else {
            let keys = thp as u64 | 2;
            thp.write((pairs as u64) << 6);
            thp = thp.add(1);
            keys
        };
        let mp = thp.add(pairs);
        mp.write(MAP_HEADER_FLATMAP);
        mp.add(1).write(pairs as u64);
        mp.add(2).write(keys);
        let mut mhp = mp.add(MAP_HEADER_FLATMAP_SZ);
        for i in 0..pairs {
            thp.write(get_term(data, 2 * i, reg, stack));
            thp = thp.add(1);
            mhp.write(get_term(data, 2 * i + 1, reg, stack));
            mhp = mhp.add(1);
        }
        process.heap.abi.htop = mhp;
        mp as u64 | 2
    }
}

/// Build a flatmap with the literal key tuple embedded by the loader.
// Port of erts/emulator/beam/beam_common.c:1925-1957 (erts_gc_new_small_map_lit), OTP-29.1.1.
#[unsafe(no_mangle)]
pub extern "C" fn erts_gc_new_small_map_lit(
    c_p: *mut ProcessHeader,
    reg: *mut u64,
    keys_literal: u64,
    live: u64,
    data: *const u64,
) -> u64 {
    let (process, registers) = crate::native_hooks::enter_runtime_reg(c_p, reg)
        .expect("generated new_small_map_lit has live process and registers");
    let n = Tuple::try_from(term(keys_literal))
        .expect("loader supplied a literal key tuple")
        .arity();
    ensure_heap(process, registers, n + 4, live as usize);
    let mp = process.heap.abi.htop;
    let stack = process.heap.abi.stop;
    // SAFETY: the checked heap tail holds the map header and n values. The tuple is a literal
    // and survives GC, and the loader supplied one operand per tuple entry.
    unsafe {
        mp.write(MAP_HEADER_FLATMAP);
        mp.add(1).write(n as u64);
        mp.add(2).write(keys_literal);
        let mhp = mp.add(MAP_HEADER_FLATMAP_SZ);
        for i in 0..n {
            mhp.add(i).write(get_term(data, i, reg, stack));
        }
        process.heap.abi.htop = mhp.add(n);
        mp as u64 | 2
    }
}

/// Apply an associative map update from an embedded key/value vector.
// Port of erts/emulator/beam/beam_common.c:1960-2192 (erts_gc_update_map_assoc), OTP-29.1.1.
#[unsafe(no_mangle)]
pub extern "C" fn erts_gc_update_map_assoc(
    c_p: *mut ProcessHeader,
    reg: *mut u64,
    live: u64,
    n: u64,
    data: *const u64,
) -> u64 {
    let (process, registers) = crate::native_hooks::enter_runtime_reg(c_p, reg)
        .expect("generated update_map_assoc has live process and registers");
    let live = live as usize;
    let n = n as usize;
    let num_updates = n / 2;
    let mut map = registers.x_reg_array[live];
    if !map.is_flatmap() {
        debug_assert!(map.is_hashmap_head());
        let stack = process.heap.abi.stop;
        let mut heap = ProcessHeapHandle(&mut process.heap);
        for i in 0..num_updates {
            let key = term(get_term(data, 2 * i, reg, stack));
            let value = term(get_term(data, 2 * i + 1, reg, stack));
            // SAFETY: the associative instruction receives a map. The branch and all
            // prior insertions select a live HAMT head.
            map = unsafe { erts_hashmap_insert(map, key, value, false, &mut heap) }
                .expect("associative hashmap insert accepts new keys");
        }
        return raw(map);
    }

    // SAFETY: the flatmap tag establishes a live map and the size field is in word one.
    let mut num_old = unsafe { map.raw_ptr().add(1).read() as usize };
    if num_old == 0 {
        return new_map(process, registers, reg, live, n, data);
    }
    let need = 2 * (num_old + num_updates) + 1 + MAP_HEADER_FLATMAP_SZ;
    if process.heap.words_left() < need {
        process.ensure_objv(need, &mut registers.x_reg_array[..=live]);
        map = registers.x_reg_array[live];
    }

    let mp = process.heap.abi.htop;
    let stack = process.heap.abi.stop;
    // SAFETY: the checked heap tail holds the pessimistic layout. The old map and the
    // register operands are live after GC. No collection occurs before the finished
    // cursors are committed, and the loader supplied a nonempty sorted update vector.
    unsafe {
        let old_mp = map.raw_ptr();
        let res = mp as u64 | 2;
        mp.write(MAP_HEADER_FLATMAP);
        let mut hp = mp.add(MAP_HEADER_FLATMAP_SZ);
        let tuple = hp.add(num_old + num_updates);
        mp.add(2).write(tuple as u64 | 2);
        let mut kp = tuple.add(1);
        let mut old_vals = old_mp.add(MAP_HEADER_FLATMAP_SZ);
        let mut old_keys = term(old_mp.add(2).read()).raw_ptr().add(1);
        let mut next = 0;
        let mut new_key = get_term(data, next, reg, stack);
        let mut left = num_updates;
        let mut changed_keys = false;
        let mut changed_values = false;
        loop {
            let key = old_keys.read();
            let order = if key == new_key {
                Ordering::Equal
            } else {
                flatmap_key_cmp(term(key), term(new_key))
            };
            if order == Ordering::Less {
                kp.write(key);
                hp.write(old_vals.read());
                kp = kp.add(1);
                hp = hp.add(1);
                old_keys = old_keys.add(1);
                old_vals = old_vals.add(1);
                num_old -= 1;
            } else {
                let value = get_term(data, next + 1, reg, stack);
                hp.write(value);
                if order == Ordering::Greater {
                    kp.write(new_key);
                    changed_keys = true;
                } else {
                    if old_vals.read() != value {
                        changed_values = true;
                    }
                    kp.write(key);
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
                kp.write(get_term(data, next + 2 * i, reg, stack));
                hp.write(get_term(data, next + 2 * i + 1, reg, stack));
                kp = kp.add(1);
                hp = hp.add(1);
            }
        } else if !changed_keys && !changed_values {
            return raw(map);
        } else if !changed_keys {
            mp.add(1).write(old_mp.add(1).read());
            mp.add(2).write(old_mp.add(2).read());
            for i in 0..num_old {
                hp.write(old_vals.add(i).read());
                hp = hp.add(1);
            }
            process.heap.abi.htop = hp;
            return res;
        } else {
            for i in 0..num_old {
                kp.write(old_keys.add(i).read());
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
        process.heap.abi.htop = kp;
        if size > MAP_SMALL_MAP_LIMIT {
            let keys = std::slice::from_raw_parts(tuple.add(1).cast::<Term>(), size);
            let values =
                std::slice::from_raw_parts(mp.add(MAP_HEADER_FLATMAP_SZ).cast::<Term>(), size);
            let mut factory = HeapFactory::proc_init(&mut process.heap);
            let mut heap = factory.open(&mut process.heap);
            let map = arinsal_term::hashmap_from_ks_and_vs_with_random(
                keys,
                values,
                &mut heap,
                &mut || arinsal_erts_process::sched_random::erts_sched_local_random(0),
            );
            factory.park(heap);
            factory.close(&mut process.heap);
            return raw(map);
        }
        res
    }
}

/// Apply an exact map update from an embedded key/value vector.
// Port of erts/emulator/beam/beam_common.c:2203-2344 (erts_gc_update_map_exact), OTP-29.1.1.
#[unsafe(no_mangle)]
pub extern "C" fn erts_gc_update_map_exact(
    c_p: *mut ProcessHeader,
    reg: *mut u64,
    live: u64,
    n: u64,
    data: *const u64,
) -> u64 {
    let (process, registers) = crate::native_hooks::enter_runtime_reg(c_p, reg)
        .expect("generated update_map_exact has live process and registers");
    let live = live as usize;
    let mut left = n as usize / 2;
    let mut map = registers.x_reg_array[live];
    if !map.is_flatmap() {
        if !map.is_hashmap_head() {
            return set_map_error(process, MapError::Badmap(map));
        }
        let stack = process.heap.abi.stop;
        let mut heap = ProcessHeapHandle(&mut process.heap);
        for i in 0..left {
            let key = term(get_term(data, 2 * i, reg, stack));
            let value = term(get_term(data, 2 * i + 1, reg, stack));
            // SAFETY: we checked the HAMT head tag, and a successful update preserves it.
            match unsafe { erts_hashmap_insert(map, key, value, true, &mut heap) } {
                Ok(updated) => map = updated,
                Err(error) => return set_map_error(process, error),
            }
        }
        return raw(map);
    }

    // SAFETY: the flatmap tag establishes a live map and the size field is in word one.
    let num_old = unsafe { map.raw_ptr().add(1).read() as usize };
    if num_old == 0 {
        let key = term(get_term(data, 0, reg, process.heap.abi.stop));
        return set_map_error(process, MapError::Badkey(key));
    }
    let need = num_old + MAP_HEADER_FLATMAP_SZ;
    if process.heap.words_left() < need {
        process.ensure_objv(need, &mut registers.x_reg_array[..=live]);
        map = registers.x_reg_array[live];
    }

    let mp = process.heap.abi.htop;
    let stack = process.heap.abi.stop;
    // SAFETY: the checked heap tail holds the complete flatmap header and values. The GC
    // rooted the original map and live operands, and none of these writes can trigger GC.
    unsafe {
        let old_mp = map.raw_ptr();
        let keys = old_mp.add(2).read();
        let old_keys = term(keys).raw_ptr().add(1);
        let old_vals = old_mp.add(MAP_HEADER_FLATMAP_SZ);
        mp.write(MAP_HEADER_FLATMAP);
        mp.add(1).write(num_old as u64);
        mp.add(2).write(keys);
        let hp = mp.add(MAP_HEADER_FLATMAP_SZ);
        let mut next = 0;
        let mut new_key = term(get_term(data, next, reg, stack));
        let mut changed = false;
        for i in 0..num_old {
            let old_value = old_vals.add(i).read();
            if !exact_eq(term(old_keys.add(i).read()), new_key) {
                hp.add(i).write(old_value);
            } else {
                let value = get_term(data, next + 1, reg, stack);
                hp.add(i).write(value);
                if value != old_value {
                    changed = true;
                }
                left -= 1;
                if left == 0 {
                    if !changed {
                        return raw(map);
                    }
                    for j in i + 1..num_old {
                        hp.add(j).write(old_vals.add(j).read());
                    }
                    process.heap.abi.htop = hp.add(num_old);
                    return mp as u64 | 2;
                }
                next += 2;
                new_key = term(get_term(data, next, reg, stack));
            }
        }
        set_map_error(process, MapError::Badkey(new_key))
    }
}
