//! Map iteration: `erts_internal:map_next/3` over flatmaps and HAMTs.
//!
//! Port of erts/emulator/beam/erl_map.c (`erts_internal_map_next_3`), OTP-29.1.1.

use super::map_get::get_ptr;
use super::map_get::read_get_ptr;
use super::{HAMT_SUBTAG_HEAD_ARRAY, HAMT_SUBTAG_HEAD_BITMAP, HAMT_SUBTAG_NODE_BITMAP, read_word};
use crate::{FLATMAP_HEADER_WORDS, MAP, NONE, POS_BIG_SUBTAG};
use arinsal_term::raw::{DEF_WSTACK_SIZE, WStackDefault, WordStack, term_from_bits};
use arinsal_term::{Header, HeapAlloc, MAX_SMALL, Term, atoms};

/// Port of erts/emulator/beam/erl_map.h:96 (MAP_SMALL_MAP_LIMIT), OTP-29.1.1.
pub(super) const MAP_SMALL_MAP_LIMIT: i32 = 32;

/// Port of erts/emulator/beam/erl_map.c:3631 (PATH_ELEM_SIZE), OTP-29.1.1.
const PATH_ELEM_SIZE: u32 = 4;

/// Port of erts/emulator/beam/erl_map.c:3634 (PATH_ELEMS_PER_DIGIT), OTP-29.1.1.
const PATH_ELEMS_PER_DIGIT: usize = 16;

/// Port of erts/emulator/beam/erl_map.c:3660 (ORDERED_ITER_FACTOR), OTP-29.1.1.
const ORDERED_ITER_FACTOR: i32 = 32;

const ITERATOR: Term = Term::atom(atoms::ITERATOR);

/// Slow path of [`hashmap_node_size`] for HAMT heads and collision tuples.
// Port of erts/emulator/beam/erl_map.c:2313-2335 (hashmap_node_size), OTP-29.1.1.
#[cold]
#[inline(never)]
unsafe fn hashmap_node_size_non_bitmap(hdr: Header, nodep: &mut *const u64) -> usize {
    match hdr.map_subtag() {
        HAMT_SUBTAG_HEAD_ARRAY => {
            // SAFETY: a live HAMT array head stores its size word before its 16 child slots.
            *nodep = unsafe { nodep.add(1) };
            16
        }
        HAMT_SUBTAG_HEAD_BITMAP => {
            // SAFETY: a live HAMT bitmap head stores its size word before its bitmap children.
            *nodep = unsafe { nodep.add(1) };
            hdr.hamt_bitmap().count_ones() as usize
        }
        _ => {
            debug_assert_eq!(hdr.thing_subtag(), 0);
            hdr.arityval()
        }
    }
}

/// Number of children in a HAMT head, bitmap node or collision tuple; advances `nodep` past
/// the head's size word.
// Port of erts/emulator/beam/erl_map.c:2313-2335 (hashmap_node_size), OTP-29.1.1.
#[inline(always)]
unsafe fn hashmap_node_size(hdr: Header, nodep: &mut *const u64) -> usize {
    if hdr.map_subtag() == HAMT_SUBTAG_NODE_BITMAP {
        hdr.hamt_bitmap().count_ones() as usize
    } else {
        // SAFETY: `hdr` is a live HAMT head or collision tuple header.
        unsafe { hashmap_node_size_non_bitmap(hdr, nodep) }
    }
}

/// Re-allocate the output block when a collision node exceeds the remaining `elems` budget.
// Port of erts/emulator/beam/erl_map.c:3910-3914 and :3987-3991, OTP-29.1.1.
#[cold]
#[inline(never)]
fn regrow_collision_block<H: HeapAlloc + ?Sized>(
    heap: &mut H,
    hp_end: *mut u64,
    hp: *mut u64,
    words: usize,
) -> (*mut u64, *mut u64) {
    heap.hrelease(hp_end, hp);
    let next = heap.alloc_halloc(words);
    (next, next.wrapping_add(words))
}

/// Ordered iterator step for `erts_internal:map_next/3`.
// Port of erts/emulator/beam/erl_map.c:3655-3707 (erts_internal_map_next_3), OTP-29.1.1.
#[inline(never)]
fn map_next_ordered<H: HeapAlloc + ?Sized>(
    heap: &mut H,
    fcalls: &mut i32,
    mut path: Term,
    map: Term,
    header: Header,
) -> Option<Term> {
    let orig_elems = (*fcalls / ORDERED_ITER_FACTOR).max(1);
    let mut elems = orig_elems;
    let needed = usize::try_from(4 * elems + 2).unwrap();
    let mut hp = heap.alloc_halloc(needed);
    let hp_end = hp.wrapping_add(needed);
    let mut result = NONE.tagged_word();
    let mut patch_ptr: *mut u64 = &raw mut result;

    while path.tagged_word() & 3 == 1 && elems > 0 {
        let lst = (path.tagged_word() - 1) as *const u64;
        let key = term_from_bits(read_word(lst, 0));
        let res = hp as u64 + 2;
        let Some(value) = get_ptr(map, key, header) else {
            // SAFETY: patch_ptr points to result or the previous initialized tuple's link slot.
            unsafe { patch_ptr.write(NONE.tagged_word()) };
            heap.hrelease(hp_end, hp);
            return None;
        };
        // SAFETY: HAlloc reserved four words per result, and elems is still positive.
        unsafe { hp.write(3 << 6) };
        // SAFETY: this is the reserved result tuple's key slot.
        unsafe { hp.wrapping_add(1).write(key.tagged_word()) };
        // SAFETY: this is the reserved result tuple's value slot.
        unsafe { hp.wrapping_add(2).write(read_get_ptr(value).tagged_word()) };
        // SAFETY: patch_ptr points to result or the previous tuple's link slot.
        unsafe { patch_ptr.write(res) };
        patch_ptr = hp.wrapping_add(3);
        hp = hp.wrapping_add(4);
        path = term_from_bits(read_word(lst, 1));
        elems -= 1;
    }

    if path.tagged_word() & 3 == 1 {
        // SAFETY: HAlloc reserved the two-word continuation after the result tuples.
        unsafe { hp.write(path.tagged_word()) };
        // SAFETY: this is the continuation cons cell's tail.
        unsafe { hp.wrapping_add(1).write(map.tagged_word()) };
        let next = hp as u64 + 1;
        hp = hp.wrapping_add(2);
        debug_assert_eq!(hp, hp_end);
        // SAFETY: patch_ptr still points to result or the latest tuple's link slot.
        unsafe { patch_ptr.write(next) };
        *fcalls = 0;
        Some(term_from_bits(result))
    } else if path == Term::NIL {
        heap.hrelease(hp_end, hp);
        // SAFETY: releasing the unused suffix preserves result and the last tuple's link.
        unsafe { patch_ptr.write(NONE.tagged_word()) };
        *fcalls = (*fcalls - ORDERED_ITER_FACTOR * (orig_elems - elems)).max(0);
        Some(term_from_bits(result))
    } else {
        // SAFETY: patch_ptr points to result or the latest tuple's link slot.
        unsafe { patch_ptr.write(NONE.tagged_word()) };
        heap.hrelease(hp_end, hp);
        None
    }
}

// Port of erts/emulator/beam/erl_map.c (erts_internal_map_next_3, flatmap branch), OTP-29.1.1.
pub(crate) fn flatmap_next<H: HeapAlloc + ?Sized>(
    map: Term,
    list_mode: bool,
    acc: Term,
    heap: &mut H,
) -> Term {
    // SAFETY: the caller selected a live flatmap.
    let mp = unsafe { map.raw_ptr() };
    // SAFETY: mp points to the live flatmap head and zero starts traversal.
    unsafe { map_next_flat(heap, Term::small(0).unwrap(), mp, list_mode, acc) }.unwrap()
}

/// Flatmap step for `erts_internal:map_next/3`.
// Port of erts/emulator/beam/erl_map.c:3709-3738 (erts_internal_map_next_3), OTP-29.1.1.
#[inline(always)]
unsafe fn map_next_flat<H: HeapAlloc + ?Sized>(
    heap: &mut H,
    path: Term,
    mp: *const u64,
    list_mode: bool,
    acc: Term,
) -> Option<Term> {
    let mut n = usize::try_from(read_word(mp, 1)).unwrap();
    let path_bits = path.tagged_word();
    // `!is_small(BIF_ARG_1) || n < unsigned_val(BIF_ARG_1)`
    if path_bits & 0xf != 0xf || path_bits >> 4 > n as u64 {
        return None;
    }
    if n == 0 {
        return Some(if list_mode { acc } else { NONE });
    }
    let ks = (read_word(mp, 2) - 2) as *const u64;
    let ks = ks.wrapping_add(1);
    let vs = mp.wrapping_add(FLATMAP_HEADER_WORDS);
    if list_mode {
        let mut hp = heap.alloc_halloc(5 * n);
        let mut res = acc.tagged_word();
        while n > 0 {
            n -= 1;
            // SAFETY: each item has a five-word reservation beginning with a tuple.
            unsafe { hp.write(2 << 6) };
            // SAFETY: n bounds the source keys and this tuple reserves one key slot.
            unsafe { hp.wrapping_add(1).write(read_word(ks, n)) };
            // SAFETY: n bounds the source values and this tuple reserves one value slot.
            unsafe { hp.wrapping_add(2).write(read_word(vs, n)) };
            // SAFETY: the reservation includes the two-word cons after the tuple.
            unsafe { hp.wrapping_add(3).write(hp as u64 + 2) };
            // SAFETY: this is the reserved cons cell's tail.
            unsafe { hp.wrapping_add(4).write(res) };
            res = hp.wrapping_add(3) as u64 + 1;
            hp = hp.wrapping_add(5);
        }
        Some(term_from_bits(res))
    } else {
        let mut hp = heap.alloc_halloc(4 * n);
        let mut res = NONE.tagged_word();
        while n > 0 {
            n -= 1;
            // SAFETY: each item has four words for an arity-three tuple.
            unsafe { hp.write(3 << 6) };
            // SAFETY: n bounds the source keys and this tuple reserves one key slot.
            unsafe { hp.wrapping_add(1).write(read_word(ks, n)) };
            // SAFETY: n bounds the source values and this tuple reserves one value slot.
            unsafe { hp.wrapping_add(2).write(read_word(vs, n)) };
            // SAFETY: the reservation includes this tuple's link to the next item.
            unsafe { hp.wrapping_add(3).write(res) };
            res = hp as u64 + 2;
            hp = hp.wrapping_add(4);
        }
        Some(term_from_bits(res))
    }
}

/// Hashmap step for `erts_internal:map_next/3`, specialized by mode (`LIST_MODE`).
// Port of erts/emulator/beam/erl_map.c:3739-4134 (erts_internal_map_next_3), OTP-29.1.1.
#[inline(always)]
unsafe fn map_next_hamt<const LIST_MODE: bool, H: HeapAlloc + ?Sized>(
    heap: &mut H,
    fcalls: &mut i32,
    path: Term,
    map: Term,
    mp: *const u64,
    acc: Term,
) -> Option<Term> {
    let map_size = read_word(mp, 1);
    let budget = (*fcalls / 4).max(1);
    let mut elems = i32::try_from((budget as u64).min(map_size)).unwrap();

    let mut curr_path: u64;
    let mut path_length: usize = 0;
    let mut path_rest: *const u64 = std::ptr::null();
    let path_bits = path.tagged_word();
    if path_bits & 0xf == 0xf {
        curr_path = path_bits >> 4;
        if curr_path == 0 && elems > MAP_SMALL_MAP_LIMIT {
            elems = MAP_SMALL_MAP_LIMIT;
        }
    } else if path_bits & 3 == 2 {
        let big = (path_bits - 2) as *const u64;
        let hdr = Header::from_bits(read_word(big, 0));
        if hdr.thing_subtag() != POS_BIG_SUBTAG {
            return None;
        }
        let arity = hdr.arityval();
        path_length = arity - 1;
        curr_path = read_word(big, 1);
        path_rest = big.wrapping_add(2);
    } else {
        return None;
    }

    let mut stack_default = WStackDefault::<DEF_WSTACK_SIZE>::new();
    let mut stack = WordStack::declare(&mut stack_default);

    // First look for the starting leaf using `path`, pushing ancestor frames on the way.
    let mut node = map.tagged_word();
    let mut ptr: *const u64;
    let mut sz: usize;
    let mut idx: usize;
    let mut i = 1usize;
    loop {
        ptr = (node - 2) as *const u64;
        let hdr = Header::from_bits(read_word(ptr, 0));
        ptr = ptr.wrapping_add(1);
        // SAFETY: the live node header determines whether ptr is on a size word.
        sz = unsafe { hashmap_node_size(hdr, &mut ptr) };

        let elem = usize::try_from(curr_path & 0xf).unwrap();
        idx = if LIST_MODE {
            sz.wrapping_sub(1).wrapping_sub(elem)
        } else {
            elem
        };
        if idx >= sz {
            return None;
        }

        let child = read_word(ptr, idx);
        if child & 2 == 0 {
            break;
        }

        let next_idx = if LIST_MODE {
            idx.wrapping_sub(1)
        } else {
            idx + 1
        };
        stack.push4(node, next_idx as u64, sz as u64, ptr as u64);
        node = child;

        curr_path >>= PATH_ELEM_SIZE;
        if i == PATH_ELEMS_PER_DIGIT {
            i = 0;
            if path_length != 0 {
                curr_path = read_word(path_rest, 0);
                path_length -= 1;
                path_rest = path_rest.wrapping_add(1);
            } else {
                curr_path = 0;
            }
        }
        i += 1;
    }

    let words_per_elem: usize = if LIST_MODE { 5 } else { 4 };
    let needed = words_per_elem * usize::try_from(elems).unwrap();
    let mut hp = heap.alloc_halloc(needed);
    let mut hp_end = hp.wrapping_add(needed);
    let orig_elems = elems;

    let mut res: u64 = if LIST_MODE { acc.tagged_word() } else { 0 };
    let mut patch_ptr: *mut u64 = &raw mut res;

    // Traverse the HAMT and emit at most `elems` pairs.
    loop {
        if LIST_MODE {
            if usize::try_from(elems).unwrap() < sz
                && idx == sz - 1
                && Header::from_bits(read_word((node - 2) as *const u64, 0)).thing_subtag() == 0
            {
                elems = i32::try_from(sz).unwrap();
                (hp, hp_end) = regrow_collision_block(heap, hp_end, hp, 5 * sz);
            }

            if idx < sz {
                let limit = i32::try_from(idx + 1).unwrap().min(elems);
                let mut p = ptr.wrapping_add(idx);
                let mut rem = limit;
                while rem != 0 {
                    let child = read_word(p, 0);
                    if child & 2 != 0 {
                        break;
                    }
                    let lst = (child - 1) as *const u64;
                    let car = read_word(lst, 0);
                    let cdr = read_word(lst, 1);
                    // SAFETY: the remaining batch reserves five words for this pair.
                    unsafe { hp.write(2 << 6) };
                    // SAFETY: this is the reserved pair tuple's key slot.
                    unsafe { hp.wrapping_add(1).write(car) };
                    // SAFETY: this is the reserved pair tuple's value slot.
                    unsafe { hp.wrapping_add(2).write(cdr) };
                    // SAFETY: the reservation includes the two-word cons after the tuple.
                    unsafe { hp.wrapping_add(3).write(hp as u64 + 2) };
                    // SAFETY: this is the reserved cons cell's tail.
                    unsafe { hp.wrapping_add(4).write(res) };
                    res = hp.wrapping_add(3) as u64 + 1;
                    hp = hp.wrapping_add(5);
                    p = p.wrapping_sub(1);
                    rem -= 1;
                }
                let done = limit - rem;
                elems -= done;
                idx = idx.wrapping_sub(usize::try_from(done).unwrap());
            }

            if elems == 0 {
                if idx < sz {
                    stack.push4(node, idx.wrapping_sub(1) as u64, sz as u64, ptr as u64);
                } else {
                    while !stack.is_empty() {
                        let p_ptr = stack.pop_word();
                        let p_sz = usize::try_from(stack.pop_word()).unwrap();
                        let p_idx = usize::try_from(stack.pop_word()).unwrap();
                        let p_node = stack.pop_word();
                        if p_idx < p_sz {
                            stack.push4(p_node, p_idx.wrapping_sub(1) as u64, p_sz as u64, p_ptr);
                            break;
                        }
                    }
                }
                break;
            } else if idx < sz {
                stack.push4(node, idx.wrapping_sub(1) as u64, sz as u64, ptr as u64);
                node = read_word(ptr, idx);
                ptr = (node - 2) as *const u64;
                let hdr = Header::from_bits(read_word(ptr, 0));
                ptr = ptr.wrapping_add(1);
                // SAFETY: the live boxed child determines whether ptr is on a size word.
                sz = unsafe { hashmap_node_size(hdr, &mut ptr) };
                idx = sz - 1;
            } else if !stack.is_empty() {
                ptr = stack.pop_word() as *const u64;
                sz = usize::try_from(stack.pop_word()).unwrap();
                idx = usize::try_from(stack.pop_word()).unwrap();
                node = stack.pop_word();
            } else {
                break;
            }
        } else {
            if usize::try_from(elems).unwrap() < sz
                && idx == 0
                && Header::from_bits(read_word((node - 2) as *const u64, 0)).thing_subtag() == 0
            {
                elems = i32::try_from(sz).unwrap();
                (hp, hp_end) = regrow_collision_block(heap, hp_end, hp, 4 * sz);
            }

            if idx < sz {
                let limit = i32::try_from(sz - idx).unwrap().min(elems);
                let mut p = ptr.wrapping_add(idx);
                let mut rem = limit;
                while rem != 0 {
                    let child = read_word(p, 0);
                    if child & 2 != 0 {
                        break;
                    }
                    let lst = (child - 1) as *const u64;
                    let car = read_word(lst, 0);
                    let cdr = read_word(lst, 1);
                    // SAFETY: patch_ptr points to res or the previous tuple's link slot.
                    unsafe { patch_ptr.write(hp as u64 + 2) };
                    // SAFETY: the remaining batch reserves four words for this tuple.
                    unsafe { hp.write(3 << 6) };
                    // SAFETY: this is the reserved tuple's key slot.
                    unsafe { hp.wrapping_add(1).write(car) };
                    // SAFETY: this is the reserved tuple's value slot.
                    unsafe { hp.wrapping_add(2).write(cdr) };
                    patch_ptr = hp.wrapping_add(3);
                    hp = hp.wrapping_add(4);
                    p = p.wrapping_add(1);
                    rem -= 1;
                }
                let done = limit - rem;
                elems -= done;
                idx += usize::try_from(done).unwrap();
            }

            if elems == 0 {
                if idx < sz {
                    stack.push4(node, (idx + 1) as u64, sz as u64, ptr as u64);
                } else {
                    while !stack.is_empty() {
                        let p_ptr = stack.pop_word();
                        let p_sz = usize::try_from(stack.pop_word()).unwrap();
                        let p_idx = usize::try_from(stack.pop_word()).unwrap();
                        let p_node = stack.pop_word();
                        if p_idx < p_sz {
                            stack.push4(p_node, (p_idx + 1) as u64, p_sz as u64, p_ptr);
                            break;
                        }
                    }
                }
                break;
            } else if idx < sz {
                stack.push4(node, (idx + 1) as u64, sz as u64, ptr as u64);
                node = read_word(ptr, idx);
                ptr = (node - 2) as *const u64;
                let hdr = Header::from_bits(read_word(ptr, 0));
                ptr = ptr.wrapping_add(1);
                // SAFETY: the live boxed child determines whether ptr is on a size word.
                sz = unsafe { hashmap_node_size(hdr, &mut ptr) };
                idx = 0;
            } else if !stack.is_empty() {
                ptr = stack.pop_word() as *const u64;
                sz = usize::try_from(stack.pop_word()).unwrap();
                idx = usize::try_from(stack.pop_word()).unwrap();
                node = stack.pop_word();
            } else {
                break;
            }
        }
    }

    if !stack.is_empty() {
        let mut depth = stack.len() / 4 + 1;
        let mut path_digits: *mut u64 = std::ptr::null_mut();
        let mut big_hp: *mut u64 = std::ptr::null_mut();
        let mut next_path: u64 = 0;

        if depth >= PATH_ELEMS_PER_DIGIT {
            let big_digits = (depth * PATH_ELEM_SIZE as usize - 1) / 64 + 1;
            let big_size = big_digits + 1;
            big_hp = heap.alloc_halloc(big_size);
            // SAFETY: the bignum reservation begins with its header.
            unsafe { big_hp.write(((big_digits as u64) << 6) | POS_BIG_SUBTAG) };
            path_digits = big_hp.wrapping_add(big_size - 1);
        }

        while !stack.is_empty() {
            let _p_ptr = stack.pop_word();
            let p_sz = usize::try_from(stack.pop_word()).unwrap();
            let path_elem = if LIST_MODE {
                let p_idx = usize::try_from(stack.pop_word()).unwrap().wrapping_add(1);
                p_sz - 1 - p_idx
            } else {
                usize::try_from(stack.pop_word()).unwrap().wrapping_sub(1)
            };
            let _p_node = stack.pop_word();

            depth -= 1;
            if depth.is_multiple_of(PATH_ELEMS_PER_DIGIT) {
                // SAFETY: every full digit of the path has a slot in the bignum reservation.
                unsafe { path_digits.write(next_path) };
                path_digits = path_digits.wrapping_sub(1);
                next_path = 0;
            }

            next_path <<= PATH_ELEM_SIZE;
            next_path |= path_elem as u64;
        }

        let path_term = if !path_digits.is_null() {
            // SAFETY: the reserved bignum has one digit slot left for the low path bits.
            unsafe { path_digits.write(next_path) };
            big_hp as u64 + 2
        } else if next_path <= MAX_SMALL as u64 {
            (next_path << 4) | 0xf
        } else {
            let big = heap.alloc_halloc(2);
            // SAFETY: HAlloc reserved the header and digit of a one-digit bignum.
            unsafe { big.write((1 << 6) | POS_BIG_SUBTAG) };
            // SAFETY: this is the reserved bignum digit.
            unsafe { big.wrapping_add(1).write(next_path) };
            big as u64 + 2
        };

        if LIST_MODE {
            let tail_hp = heap.alloc_halloc(4);
            // SAFETY: the four-word allocation starts with the map/result cons cell.
            unsafe { tail_hp.write(map.tagged_word()) };
            // SAFETY: this is the allocated map/result cell's tail.
            unsafe { tail_hp.wrapping_add(1).write(res) };
            res = tail_hp as u64 + 1;
            // SAFETY: the second reserved cell starts with the continuation path.
            unsafe { tail_hp.wrapping_add(2).write(path_term) };
            // SAFETY: this is the allocated continuation cell's tail.
            unsafe { tail_hp.wrapping_add(3).write(res) };
            res = tail_hp.wrapping_add(2) as u64 + 1;
        } else {
            let next_hp = heap.alloc_halloc(2);
            // SAFETY: HAlloc reserved a two-word continuation cell.
            unsafe { next_hp.write(path_term) };
            // SAFETY: the second reserved word stores the map as the cell's tail.
            unsafe { next_hp.wrapping_add(1).write(map.tagged_word()) };
            // SAFETY: patch_ptr points to res or to the previous result tuple's link slot.
            unsafe { patch_ptr.write(next_hp as u64 + 1) };
        }
    } else {
        if !LIST_MODE {
            // SAFETY: patch_ptr points to res or to the previous result tuple's link slot.
            unsafe { patch_ptr.write(NONE.tagged_word()) };
        }
        heap.hrelease(hp_end, hp);
    }

    *fcalls -= 4 * (orig_elems - elems);
    Some(term_from_bits(res))
}

/// `erts_internal:map_next/3`. Returns `None` on `BADARG`.
// Port of erts/emulator/beam/erl_map.c:3636-4135 (erts_internal_map_next_3), OTP-29.1.1.
#[inline(always)]
pub fn erts_internal_map_next_3<H: HeapAlloc + ?Sized>(
    heap: &mut H,
    fcalls: &mut i32,
    [path, map, mode]: [Term; 3],
) -> Option<Term> {
    let map_bits = map.tagged_word();
    if map_bits & 3 != 2 {
        return None;
    }
    let mp = (map_bits - 2) as *const u64;
    // SAFETY: `map` is a live boxed term; reading its header word is valid.
    let hdr = Header::from_bits(unsafe { *mp });
    if hdr.thing_subtag() != MAP {
        return None;
    }

    let list_mode = if mode == ITERATOR {
        false
    } else if mode == Term::NIL || mode.tagged_word() & 3 == 1 {
        true
    } else {
        return None;
    };

    if !list_mode && (path.tagged_word() & 3 == 1 || path == Term::NIL) {
        return map_next_ordered(heap, fcalls, path, map, hdr);
    }

    if hdr.map_kind() == 0 {
        // SAFETY: the header selects a live flatmap.
        unsafe { map_next_flat(heap, path, mp, list_mode, mode) }
    } else {
        #[cfg(target_arch = "x86_64")]
        if std::arch::is_x86_feature_detected!("popcnt") {
            // SAFETY: the processor has the instruction and the header selects a live HAMT head.
            return unsafe { map_next_hamt_popcnt(heap, fcalls, path, map, mp, list_mode, mode) };
        }
        // SAFETY: the header selects a live HAMT head.
        unsafe { map_next_hamt_mode(heap, fcalls, path, map, mp, list_mode, mode) }
    }
}

/// [`map_next_hamt_mode`] with the size of a node counted by one instruction. How long a node's
/// run of pairs is hangs on that count, so each wrong guess of it waits for the count.
///
/// # Safety
/// As for [`map_next_hamt`], and the processor has `popcnt`.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "popcnt")]
unsafe fn map_next_hamt_popcnt<H: HeapAlloc + ?Sized>(
    heap: &mut H,
    fcalls: &mut i32,
    path: Term,
    map: Term,
    mp: *const u64,
    list_mode: bool,
    acc: Term,
) -> Option<Term> {
    // SAFETY: the caller's contract.
    unsafe { map_next_hamt_mode(heap, fcalls, path, map, mp, list_mode, acc) }
}

/// [`map_next_hamt`] in the mode asked for.
///
/// # Safety
/// `mp` is the head of the live HAMT `map`.
#[inline(always)]
unsafe fn map_next_hamt_mode<H: HeapAlloc + ?Sized>(
    heap: &mut H,
    fcalls: &mut i32,
    path: Term,
    map: Term,
    mp: *const u64,
    list_mode: bool,
    acc: Term,
) -> Option<Term> {
    if list_mode {
        // SAFETY: the caller's contract.
        unsafe { map_next_hamt::<true, H>(heap, fcalls, path, map, mp, acc) }
    } else {
        // SAFETY: the caller's contract.
        unsafe { map_next_hamt::<false, H>(heap, fcalls, path, map, mp, acc) }
    }
}
