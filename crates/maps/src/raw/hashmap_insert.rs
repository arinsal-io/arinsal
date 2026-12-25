//! HAMT insertion: `erts_hashmap_insert_down` walks to the leaf, `erts_hashmap_insert_up` rebuilds the path.
//!
//! Port of erts/emulator/beam/erl_map.c (`erts_hashmap_insert`, `erts_hashmap_insert_down`,
//! `erts_hashmap_insert_up`), OTP-29.1.1.

use super::{
    DEF_ESTACK_SIZE, HAMT_HEAD_ARRAY_SZ, HAMT_MAX_LEVEL, HAMT_SUBTAG_HEAD_ARRAY,
    HAMT_SUBTAG_HEAD_BITMAP, HAMT_SUBTAG_NODE_BITMAP, MAP_HEADER_HAMT_HEAD_ARRAY, bad_primary_tag,
    boxed, cons, hashmap_bitcount, hashmap_index, read_word,
};
use crate::{exact_cmp, header};
use arinsal_term::raw::estack::ErtsEStack;
use arinsal_term::raw::term_from_bits;
use arinsal_term::{Header, HeapAlloc, Term, exact_eq, internal_hash};
use std::mem::MaybeUninit;

/// `Map#{Key => Value}` / `Map#{Key := Value}` on a HAMT.
///
/// Callers pass a live HAMT head, as every `erts_hashmap_insert` caller does.
// Port of erts/emulator/beam/erl_map.c:2477-2520 (erts_hashmap_insert), OTP-29.1.1.
pub(crate) fn hashmap_insert<H: HeapAlloc + ?Sized>(
    map: Term,
    key: Term,
    value: Term,
    is_update: bool,
    heap: &mut H,
) -> Term {
    // DECLARE_ESTACK(stack)
    let mut default = [MaybeUninit::uninit(); DEF_ESTACK_SIZE];
    let mut stack = ErtsEStack::<u64, DEF_ESTACK_SIZE>::new(&mut default);
    let mut size = 0;
    let mut upsz = 0;
    if !erts_hashmap_insert_down(
        internal_hash(key),
        key,
        value,
        map,
        &mut size,
        &mut upsz,
        &mut stack,
        is_update,
    ) {
        // We are updating and the key does not exist.
        return Term::NON_VALUE;
    }
    if size == 0 {
        // We are putting the same key-value.
        return map;
    }
    // We are putting a new value (under a new or existing key).
    let hp = heap.alloc_halloc(size);
    erts_hashmap_insert_up(hp, key, value, upsz, &mut stack)
    // DESTROY_ESTACK happens in ErtsEStack's Drop.
}

/// Walk down to the insertion point, pushing what `erts_hashmap_insert_up` rebuilds, and size
/// the new nodes. Returns false when `is_update` and the key is absent.
///
// Port of erts/emulator/beam/erl_map.c:2522-2670 (erts_hashmap_insert_down), OTP-29.1.1.
// `node` is a live HAMT node and `hx` the hash of `key`, as `hashmap_insert` guarantees.
#[allow(clippy::too_many_arguments)]
#[inline(always)]
fn erts_hashmap_insert_down(
    mut hx: u64,
    key: Term,
    value: Term,
    mut node: Term,
    sz: &mut usize,
    update_size: &mut u64,
    sp: &mut ErtsEStack<'_, u64, DEF_ESTACK_SIZE>,
    is_update: bool,
) -> bool {
    let mut lvl = 0;
    let mut size = 0;
    *update_size = 1;

    'unroll: {
        let ckey = 'subnodes: loop {
            match node.tagged_word() & 3 {
                // LEAF NODE [K|V]
                1 => {
                    // SAFETY: this live list node is a HAMT leaf.
                    let ptr = unsafe { node.raw_ptr() };
                    let ckey = term_from_bits(read_word(ptr, 0));
                    if exact_eq(ckey, key) {
                        if read_word(ptr, 1) == value.tagged_word() {
                            *sz = 0; // same value, same map, no heap needed
                            return true;
                        }
                        *update_size = 0;
                        break 'unroll;
                    }
                    if is_update {
                        return false;
                    }
                    break 'subnodes ckey;
                }
                2 => {
                    // SAFETY: this live boxed node is part of the HAMT.
                    let ptr = unsafe { node.raw_ptr() };
                    let hdr = Header::from_bits(read_word(ptr, 0));
                    match hdr.map_subtag() {
                        HAMT_SUBTAG_HEAD_ARRAY => {
                            let ix = hashmap_index(hx);
                            hx >>= 4;
                            lvl += 1;
                            size += HAMT_HEAD_ARRAY_SZ;
                            sp.push2(u64::from(ix), node.tagged_word());
                            node = term_from_bits(read_word(ptr, ix as usize + 2));
                        }
                        HAMT_SUBTAG_NODE_BITMAP => {
                            let hval = hdr.hamt_bitmap();
                            let ix = hashmap_index(hx);
                            let bp = 1_u16 << ix;
                            let (slot, n) = if hval == 0xffff {
                                (ix, 16)
                            } else {
                                (hashmap_bitcount(hval & (bp - 1)), hashmap_bitcount(hval))
                            };
                            sp.push4(
                                u64::from(n),
                                u64::from(bp),
                                u64::from(slot),
                                node.tagged_word(),
                            );
                            if bp & hval == 0 {
                                // not occupied
                                if is_update {
                                    return false;
                                }
                                size += n as usize + 2;
                                break 'unroll;
                            }
                            hx >>= 4;
                            lvl += 1;
                            node = term_from_bits(read_word(ptr, slot as usize + 1));
                            size += 1 + n as usize;
                        }
                        HAMT_SUBTAG_HEAD_BITMAP => {
                            let hval = hdr.hamt_bitmap();
                            let ix = hashmap_index(hx);
                            let bp = 1_u16 << ix;
                            let slot = hashmap_bitcount(hval & (bp - 1));
                            let n = hashmap_bitcount(hval);
                            sp.push4(
                                u64::from(n),
                                u64::from(bp),
                                u64::from(slot),
                                node.tagged_word(),
                            );
                            // occupied
                            if bp & hval != 0 {
                                hx >>= 4;
                                lvl += 1;
                                node = term_from_bits(read_word(ptr, slot as usize + 2));
                                size += 2 + n as usize;
                                continue;
                            }
                            // not occupied
                            if is_update {
                                return false;
                            }
                            size += 2 + n as usize + 1;
                            break 'unroll;
                        }
                        _ => {
                            // collision node: is_arity_value(hdr)
                            let n = hdr.arityval();
                            let mut slot = 0;
                            while slot < n {
                                let leaf = term_from_bits(read_word(ptr, 1 + slot));
                                // SAFETY: a collision tuple contains live list leaves.
                                let kv = unsafe { leaf.raw_ptr() };
                                let c = exact_cmp(key, term_from_bits(read_word(kv, 0)), false);
                                if c == 0 {
                                    if read_word(kv, 1) == value.tagged_word() {
                                        *sz = 0;
                                        return true;
                                    }
                                    *update_size = 0;
                                    size += 1 + n;
                                    sp.push3(slot as u64, 0, node.tagged_word());
                                    break 'unroll;
                                }
                                if c < 0 {
                                    break;
                                }
                                slot += 1;
                            }
                            if is_update {
                                return false;
                            }
                            size += 1 + n + 1;
                            sp.push3(slot as u64, 1, node.tagged_word());
                            break 'unroll;
                        }
                    }
                }
                _ => bad_primary_tag(node.tagged_word()),
            }
        };

        // insert_subnodes
        if lvl < HAMT_MAX_LEVEL {
            // hashmap_restore_hash(clvl, ckey); clvl tracks lvl throughout the loop.
            let mut chx = internal_hash(ckey) >> (4 * lvl);
            loop {
                let ix = hashmap_index(hx);
                let cix = hashmap_index(chx);
                if cix != ix {
                    size += 1 + 2;
                    sp.push4(u64::from(cix), u64::from(ix), 0, node.tagged_word());
                    break 'unroll;
                }
                sp.push4(0, 1 << ix, 0, header(1, 0));
                size += 1 + 1;
                hx >>= 4;
                lvl += 1;
                chx >>= 4;
                if lvl >= HAMT_MAX_LEVEL {
                    break;
                }
            }
        }
        size += 1 + 2;
        sp.push2(1, node.tagged_word());
    }
    *sz = size + 2; // res cons
    true
}

/// Rebuild the path from the leaf up into `hp`; returns the new map.
///
// Port of erts/emulator/beam/erl_map.c:2672-2794 (erts_hashmap_insert_up), OTP-29.1.1.
// `hp` has the words `erts_hashmap_insert_down` counted, and `sp` the entries it pushed.
#[inline(always)]
fn erts_hashmap_insert_up(
    mut hp: *mut u64,
    key: Term,
    value: Term,
    update_size: u64,
    sp: &mut ErtsEStack<'_, u64, DEF_ESTACK_SIZE>,
) -> Term {
    let mut res = cons(hp);
    // SAFETY: the down walk reserved a two-word leaf at the start of the block.
    unsafe { hp.write(key.tagged_word()) };
    // SAFETY: the new leaf's second word belongs to the same reservation.
    unsafe { hp.wrapping_add(1).write(value.tagged_word()) };
    hp = hp.wrapping_add(2);

    loop {
        let node = sp.pop();
        // Header words on the stack stand for fresh subnodes: `fake` takes the place of the
        // source node, as erts does with `make_boxed(&fake)`.
        let fake = node;
        match node & 3 {
            1 => {
                let nhp = hp;
                let is_collision_node = sp.pop() != 0;
                let leaf = term_from_bits(node);
                if is_collision_node {
                    // SAFETY: the down walk reserved an arity word and two leaves here.
                    unsafe { hp.write(2 << 6) };
                    hp = hp.wrapping_add(1);
                    // SAFETY: the stack retains the live leaf that collided with the key.
                    let input = unsafe { leaf.raw_ptr() };
                    if exact_cmp(key, term_from_bits(read_word(input, 0)), false) < 0 {
                        // SAFETY: the collision tuple has two reserved leaf slots.
                        unsafe { hp.write(res.tagged_word()) };
                        // SAFETY: this is the second reserved collision slot.
                        unsafe { hp.wrapping_add(1).write(node) };
                    } else {
                        // SAFETY: the collision tuple has two reserved leaf slots.
                        unsafe { hp.write(node) };
                        // SAFETY: this is the second reserved collision slot.
                        unsafe { hp.wrapping_add(1).write(res.tagged_word()) };
                    }
                    hp = hp.wrapping_add(2);
                    res = boxed(nhp);
                    if sp.is_empty() {
                        return res;
                    }
                    continue;
                }
                let ix = sp.pop();
                let cix = sp.pop();
                // SAFETY: the down walk reserved a bitmap word and two child slots.
                unsafe { hp.write(header(1, (1_u16 << ix) | (1_u16 << cix))) };
                hp = hp.wrapping_add(1);
                if ix < cix {
                    // SAFETY: this is the first reserved bitmap child slot.
                    unsafe { hp.write(res.tagged_word()) };
                    // SAFETY: this is the second reserved bitmap child slot.
                    unsafe { hp.wrapping_add(1).write(node) };
                } else {
                    // SAFETY: this is the first reserved bitmap child slot.
                    unsafe { hp.write(node) };
                    // SAFETY: this is the second reserved bitmap child slot.
                    unsafe { hp.wrapping_add(1).write(res.tagged_word()) };
                }
                hp = hp.wrapping_add(2);
                res = boxed(nhp);
            }
            0 | 2 => {
                let mut ptr: *const u64 = if node & 3 == 0 {
                    // subnodes, fake it
                    std::ptr::addr_of!(fake)
                } else {
                    // SAFETY: this entry refers to an existing boxed node still on the heap.
                    unsafe { term_from_bits(node).raw_ptr() }
                };
                let hdr = Header::from_bits(read_word(ptr, 0));
                let nhp = hp;
                match hdr.map_subtag() {
                    HAMT_SUBTAG_HEAD_ARRAY => {
                        let slot = usize::try_from(sp.pop()).unwrap();
                        let mut n = HAMT_HEAD_ARRAY_SZ - 2;
                        // SAFETY: the down walk reserved a complete array head here.
                        unsafe { hp.write(MAP_HEADER_HAMT_HEAD_ARRAY) };
                        hp = hp.wrapping_add(1);
                        ptr = ptr.wrapping_add(1);
                        // SAFETY: this is the reserved array head's size word.
                        unsafe { hp.write(read_word(ptr, 0).wrapping_add(update_size)) };
                        hp = hp.wrapping_add(1);
                        ptr = ptr.wrapping_add(1);
                        while n > 0 {
                            n -= 1;
                            // SAFETY: the remaining count bounds both array child cursors.
                            unsafe { hp.write(read_word(ptr, 0)) };
                            hp = hp.wrapping_add(1);
                            ptr = ptr.wrapping_add(1);
                        }
                        // SAFETY: slot was selected by a hash nibble in the 16-child head.
                        unsafe { nhp.wrapping_add(slot + 2).write(res.tagged_word()) };
                        res = boxed(nhp);
                    }
                    HAMT_SUBTAG_NODE_BITMAP | HAMT_SUBTAG_HEAD_BITMAP => {
                        let is_head = hdr.map_subtag() == HAMT_SUBTAG_HEAD_BITMAP;
                        let mut slot = usize::try_from(sp.pop()).unwrap();
                        let bp = u16::try_from(sp.pop()).unwrap();
                        let mut n = usize::try_from(sp.pop()).unwrap();
                        let hval = hdr.hamt_bitmap();
                        // SAFETY: the down walk reserved this bitmap header and its children.
                        unsafe { hp.write(header(if is_head { 3 } else { 1 }, hval | bp)) };
                        hp = hp.wrapping_add(1);
                        ptr = ptr.wrapping_add(1);
                        if is_head {
                            // SAFETY: the bitmap head reserves and stores a size word here.
                            unsafe { hp.write(read_word(ptr, 0).wrapping_add(update_size)) };
                            hp = hp.wrapping_add(1);
                            ptr = ptr.wrapping_add(1);
                        }
                        n -= slot;
                        while slot > 0 {
                            slot -= 1;
                            // SAFETY: slot counts the remaining children before the edit.
                            unsafe { hp.write(read_word(ptr, 0)) };
                            hp = hp.wrapping_add(1);
                            ptr = ptr.wrapping_add(1);
                        }
                        // SAFETY: the down walk reserved the inserted or replaced child slot.
                        unsafe { hp.write(res.tagged_word()) };
                        hp = hp.wrapping_add(1);
                        if hval & bp != 0 {
                            ptr = ptr.wrapping_add(1);
                            n -= 1;
                        }
                        while n > 0 {
                            n -= 1;
                            // SAFETY: n bounds the remaining source and destination children.
                            unsafe { hp.write(read_word(ptr, 0)) };
                            hp = hp.wrapping_add(1);
                            ptr = ptr.wrapping_add(1);
                        }
                        if is_head && (hval | bp) == 0xffff {
                            // SAFETY: nhp still points to this newly built head's header.
                            unsafe { nhp.write(MAP_HEADER_HAMT_HEAD_ARRAY) };
                        }
                        res = boxed(nhp);
                    }
                    _ => {
                        // collision node: is_arity_value(hdr)
                        let mut n = hdr.arityval();
                        let is_insert = sp.pop() != 0;
                        let slot = usize::try_from(sp.pop()).unwrap();
                        n += usize::from(is_insert);
                        // SAFETY: the down walk reserved this collision tuple's arity word.
                        unsafe { hp.write((n as u64) << 6) };
                        hp = hp.wrapping_add(1);
                        ptr = ptr.wrapping_add(1);
                        let mut ix = 0;
                        while ix < slot {
                            ix += 1;
                            // SAFETY: slot bounds the existing leaves preceding the edit.
                            unsafe { hp.write(read_word(ptr, 0)) };
                            hp = hp.wrapping_add(1);
                            ptr = ptr.wrapping_add(1);
                        }
                        // SAFETY: the down walk reserved a slot for the edited leaf.
                        unsafe { hp.write(res.tagged_word()) };
                        hp = hp.wrapping_add(1);
                        ix += 1;
                        if !is_insert {
                            ptr = ptr.wrapping_add(1);
                        }
                        while ix < n {
                            ix += 1;
                            // SAFETY: the remaining arity bounds both collision leaf cursors.
                            unsafe { hp.write(read_word(ptr, 0)) };
                            hp = hp.wrapping_add(1);
                            ptr = ptr.wrapping_add(1);
                        }
                        res = boxed(nhp);
                    }
                }
            }
            _ => bad_primary_tag(node),
        }
        if sp.is_empty() {
            return res;
        }
    }
}
