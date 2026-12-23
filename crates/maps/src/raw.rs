//! Port of `erts/emulator/beam/erl_map.c` and `jit/beam_jit_common.cpp`, OTP-29.1.1.

use crate::{
    CheckedFlatMap, FLATMAP_HEADER_WORDS, LIMIT, MAP, MAP_HEADER_FLATMAP, MapError, MapResult,
    NONE, POS_BIG_SUBTAG, exact_cmp, header, is_atom_bits, merge,
};
use arinsal_term::raw::estack::ErtsEStack;
use arinsal_term::raw::pstack::PStack;
use arinsal_term::raw::{
    Cons, DEF_WSTACK_SIZE, MapRef, Tuple2, WStackDefault, WordStack, halloc_uninit, term_from_bits,
};
use arinsal_term::{ExitMode, erts_exit};
use arinsal_term::{Header, HeapAlloc, MAX_SMALL, Term, atoms, exact_eq, internal_hash};
use std::mem::MaybeUninit;
use std::ptr::NonNull;

/// Reserve uninitialized words for a flatmap.
// Port of erts/emulator/beam/erl_map.c (hashmap_from_validated_list, hashmap_delete), OTP-29.1.1.
#[inline(always)]
pub(crate) fn produce<H: HeapAlloc + ?Sized>(
    heap: &mut H,
    words: usize,
) -> (&mut [MaybeUninit<u64>], *mut u64) {
    halloc_uninit(heap, words).into_words()
}

// Port of erts/emulator/beam/erl_term.h (make_boxed, make_list), OTP-29.1.1.
#[inline(always)]
pub(crate) fn boxed(ptr: *mut u64) -> Term {
    term_from_bits(ptr as u64 | 2)
}

#[inline(always)]
pub(crate) fn cons(ptr: *mut u64) -> Term {
    term_from_bits(ptr as u64 | 1)
}

// Port of erts/emulator/beam/erl_map.h (flatmap_get_size, hashmap_size), OTP-29.1.1.
#[inline(always)]
pub(crate) fn map_size(map: Term) -> usize {
    // SAFETY: the caller checked that the term is a live map head.
    let ptr = unsafe { map.raw_ptr() };
    usize::try_from(read_word(ptr, 1)).unwrap()
}

// Port of erts/emulator/beam/erl_map.h (flatmap_get_keys), OTP-29.1.1.
#[inline(always)]
pub(crate) fn flatmap_keys_tuple(map: Term) -> Term {
    // SAFETY: the caller checked that the term is a live flatmap head.
    let ptr = unsafe { map.raw_ptr() };
    term_from_bits(read_word(ptr, 2))
}

// Port of erts/emulator/beam/erl_map.h (flatmap_val), OTP-29.1.1.
#[inline(always)]
pub(crate) fn flatmap_ref(map: &CheckedFlatMap) -> MapRef<'_> {
    // SAFETY: the checked flatmap and its key tuple remain live during this operation.
    unsafe { MapRef::flatmap_val(map.term()) }
}

// Port of erts/emulator/beam/erl_map.c (map_merge_mixed), OTP-29.1.1.
#[inline(always)]
pub(crate) fn flatmap_on_heap<H: HeapAlloc + ?Sized>(map: Term, _heap: &H) -> MapRef<'_> {
    // SAFETY: the BIF input is a flatmap and its key tuple remains live under the heap borrow.
    unsafe { MapRef::flatmap_val(map) }
}

// Port of erts/emulator/beam/erl_map.c (flatmap_merge, erts_maps_take), OTP-29.1.1.
#[inline(always)]
pub(crate) fn produce_with_flatmaps<H: HeapAlloc + ?Sized, const N: usize>(
    heap: &mut H,
    words: usize,
    maps: [Term; N],
) -> (&mut [MaybeUninit<u64>], *mut u64, [MapRef<'_>; N]) {
    let (output, hp) = produce(heap, words);
    // SAFETY: HAlloc preserves the live input maps and reserves disjoint output storage.
    let views = maps.map(|map| unsafe { MapRef::flatmap_val(map) });
    (output, hp, views)
}

// Port of erts/emulator/beam/erl_map.c (erts_maps_take), OTP-29.1.1.
#[inline(always)]
pub(crate) fn copy_terms(dst: &mut [MaybeUninit<u64>], src: &[Term]) {
    // SAFETY: Term is transparent over u64. The initialized source supplies every tagged word.
    let words = unsafe { std::slice::from_raw_parts(src.as_ptr().cast(), src.len()) };
    dst.write_copy_of_slice(words);
}

/// Insert in a HAMT already selected by the caller's map-header check.
///
/// # Safety
/// `map` must be a live HAMT head.
// Port of erts/emulator/beam/erl_map.c:2477-2794 (erts_hashmap_insert), OTP-29.1.1.
#[inline]
pub unsafe fn erts_hashmap_insert<H: HeapAlloc + ?Sized>(
    map: Term,
    key: Term,
    value: Term,
    is_update: bool,
    heap: &mut H,
) -> Term {
    hashmap_insert(map, key, value, is_update, heap)
}

/// `DEF_ESTACK_SIZE` words: the default array of `DECLARE_ESTACK`.
const DEF_ESTACK_SIZE: usize = 16;
/// `HAMT_MAX_LEVEL`: `sizeof(erts_ihash_t) * CHAR_BIT / 4`.
const HAMT_MAX_LEVEL: usize = 16;
const HAMT_HEAD_ARRAY_SZ: usize = 18;
/// `MAP_HEADER_HAMT_HEAD_ARRAY`.
const MAP_HEADER_HAMT_HEAD_ARRAY: u64 = header(2, 0xffff);

/// `hashmap_bitcount`.
const fn hashmap_bitcount(word: u16) -> u32 {
    word.count_ones()
}
/// `erts_exit(ERTS_ERROR_EXIT, "bad primary tag %p\r\n", node)`.
#[cold]
#[inline(never)]
fn bad_primary_tag(node: u64) -> ! {
    erts_exit(ExitMode::Abort, &format!("bad primary tag {node:#x}\r\n"))
}
/// `hashmap_index`.
#[inline(always)]
fn hashmap_index(hx: u64) -> u32 {
    u32::try_from(hx & 0xf).unwrap()
}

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

/// Gets map elements from loader triplets and writes them into the compiled destinations.
/// BeamAsm supplies a live map and at least one loader triplet, with destinations in `reg`
/// and `stack`.
// Port of erts/emulator/beam/jit/beam_jit_common.cpp:706-767 (beam_jit_get_map_elements), OTP-29.1.1.
#[unsafe(no_mangle)]
pub extern "C" fn beam_jit_get_map_elements(
    map: Term,
    reg: *mut Term,
    stack: *mut Term,
    mut n: u64,
    mut fs: *mut u64,
) -> u64 {
    if map.is_flatmap() {
        // SAFETY: the flatmap is live and no collection takes place in this operation.
        let mp = unsafe { map.raw_ptr() };
        let mut size = read_word(mp, 1);
        if size == 0 {
            return 0;
        }
        // SAFETY: the validated map's key tuple stays live with it.
        let mut keys = unsafe { term_from_bits(read_word(mp, 2)).raw_ptr() }.wrapping_add(1);
        let mut values = mp.wrapping_add(FLATMAP_HEADER_WORDS);
        while size != 0 {
            if exact_eq(
                term_from_bits(read_word(fs, 0)),
                term_from_bits(read_word(keys, 0)),
            ) {
                put_term_reg(
                    term_from_bits(read_word(values, 0)),
                    read_word(fs, 1),
                    reg,
                    stack,
                );
                n -= 1;
                fs = fs.wrapping_add(3);
                if n == 0 {
                    return 1;
                }
            }
            keys = keys.wrapping_add(1);
            values = values.wrapping_add(1);
            size -= 1;
        }
        return 0;
    }

    debug_assert!(map.is_hashmap_head());
    while n != 0 {
        let hash = read_word(fs, 2);
        let key = term_from_bits(read_word(fs, 0));
        debug_assert_eq!(hash, internal_hash(key));
        let Some(value) = hashmap_get_ptr(map, key, hash) else {
            return 0;
        };
        put_term_reg(read_get_ptr(value), read_word(fs, 1), reg, stack);
        fs = fs.wrapping_add(3);
        n -= 1;
    }
    1
}

#[inline(always)]
fn read_word(words: *const u64, index: usize) -> u64 {
    // SAFETY: callers select an initialized word of a live node, list, or loader triplet.
    unsafe { words.wrapping_add(index).read() }
}

// Port of erts/emulator/beam/beam_common.h:135-149 (PUT_TERM_REG), OTP-29.1.1.
#[inline(always)]
fn put_term_reg(value: Term, descriptor: u64, reg: *mut Term, stack: *mut Term) {
    const LOADER_X_REG: u64 = 0x3;
    const LOADER_Y_REG: u64 = 0x7;
    let index = usize::try_from(descriptor >> 4).unwrap();
    match descriptor & 0xf {
        LOADER_X_REG => {
            // SAFETY: the loader encodes an in-bounds X register in reg.
            unsafe { reg.wrapping_add(index).write(value) };
        }
        LOADER_Y_REG => {
            // SAFETY: the loader encodes an in-bounds Y register on the stack.
            unsafe { stack.wrapping_add(index).write(value) };
        }
        _ => debug_assert!(false, "invalid map element destination"),
    }
}

// Port of erts/emulator/beam/erl_map.c:2881-3184 (hashmap_delete), OTP-29.1.1.
// Shape values model THE_NON_VALUE, a list leaf, and a boxed subtree.
pub(crate) fn hashmap_delete<H: HeapAlloc + ?Sized>(
    map: Term,
    key: Term,
    map_size: usize,
    heap: &mut H,
    mut value: Option<&mut Option<Term>>,
) -> Term {
    let mut default = [MaybeUninit::uninit(); DEF_ESTACK_SIZE];
    let mut stack = ErtsEStack::<u64, DEF_ESTACK_SIZE>::new(&mut default);
    let mut node = map;
    let mut reserve_words = 0;
    let mut hash = internal_hash(key);

    loop {
        if node.tagged_word() & 3 == 1 {
            // SAFETY: the list tag identifies a live leaf reached from the input map.
            let leaf = unsafe { node.raw_ptr() };
            if !exact_eq(term_from_bits(read_word(leaf, 0)), key) {
                return Term::NON_VALUE;
            }
            if let Some(output) = value.as_mut() {
                **output = Some(term_from_bits(read_word(leaf, 1)));
            }
            break;
        }

        // SAFETY: this live node is a boxed head, bitmap node, or collision tuple.
        let source = unsafe { node.raw_ptr() };
        let h = Header::from_bits(read_word(source, 0));
        if h.thing_subtag() == 0 {
            let arity = h.arityval();
            let mut index = 0;
            while index < arity {
                let leaf = term_from_bits(read_word(source, 1 + index));
                // SAFETY: slots within the collision tuple contain live list leaves.
                let pair = unsafe { leaf.raw_ptr() };
                if exact_eq(term_from_bits(read_word(pair, 0)), key) {
                    if let Some(output) = value.as_mut() {
                        **output = Some(term_from_bits(read_word(pair, 1)));
                    }
                    break;
                }
                index += 1;
            }
            if index == arity {
                return Term::NON_VALUE;
            }
            stack.push2(index as u64, node.tagged_word());
            reserve_words += arity + 1;
            break;
        }

        let kind = h.map_kind();
        let slot = hashmap_index(hash);
        if kind == 2 {
            hash >>= 4;
            reserve_words += HAMT_HEAD_ARRAY_SZ;
            stack.push2(u64::from(slot), node.tagged_word());
            node = term_from_bits(read_word(source, 2 + slot as usize));
            continue;
        }
        let bitmap = h.hamt_bitmap();
        let bit = 1_u16 << slot;
        let (index, count) = if kind == 1 && bitmap == u16::MAX {
            (slot, 16)
        } else {
            if kind == 1 && bitmap & bit == 0 {
                return Term::NON_VALUE;
            }
            (
                hashmap_bitcount(bitmap & (bit - 1)),
                hashmap_bitcount(bitmap),
            )
        };
        stack.push4(
            u64::from(count),
            u64::from(bit),
            u64::from(index),
            node.tagged_word(),
        );
        if kind == 3 && bitmap & bit == 0 {
            return Term::NON_VALUE;
        }
        hash >>= 4;
        let offset = if kind == 3 { 2 } else { 1 };
        reserve_words += count as usize + offset;
        node = term_from_bits(read_word(source, offset + index as usize));
    }

    // Port of erts/emulator/beam/erl_map.c (hashmap_delete), OTP-29.1.1.
    // erts flattens only after the deletion walk has already found the key.
    let new_size = map_size - 1;
    if new_size <= LIMIT {
        drop(stack);
        return merge::flatmap_from_hashmap_without(map, key, new_size, heap);
    }

    let need_words = reserve_words
        .checked_sub(1)
        .expect("a hashmap deletion path reserves at least one word");
    let mut cursor = heap.alloc_halloc(need_words);
    let start = cursor;
    let mut replacement = Term::NON_VALUE;

    while !stack.is_empty() {
        let frame = term_from_bits(stack.pop());
        // SAFETY: the down walk saved this boxed node and HAlloc preserves it.
        let source = unsafe { frame.raw_ptr() };
        let h = Header::from_bits(read_word(source, 0));
        if h.thing_subtag() == 0 {
            let arity = h.arityval();
            let index = usize::try_from(stack.pop()).unwrap();
            if arity == 2 {
                replacement = term_from_bits(read_word(source, 1 + (1 - index)));
                continue;
            }
            // SAFETY: the deletion walk reserved the resized collision tuple here.
            unsafe { cursor.write(((arity - 1) as u64) << 6) };
            let next = hashmap_delete_copy(cursor.wrapping_add(1), source.wrapping_add(1), index);
            let next = hashmap_delete_copy(next, source.wrapping_add(2 + index), arity - index - 1);
            replacement = boxed(cursor);
            cursor = next;
            continue;
        }

        let kind = h.map_kind();
        if kind == 2 {
            let removed_slot = usize::try_from(stack.pop()).unwrap();
            if replacement.is_non_value() {
                let bitmap = u16::MAX ^ (1 << removed_slot);
                // SAFETY: the reserved block includes a head with 15 children.
                unsafe { cursor.write(header(3, bitmap)) };
                // SAFETY: both the original and new head have a size word.
                unsafe { cursor.wrapping_add(1).write(read_word(source, 1) - 1) };
                let next = hashmap_delete_copy(
                    cursor.wrapping_add(2),
                    source.wrapping_add(2),
                    removed_slot,
                );
                let next = hashmap_delete_copy(
                    next,
                    source.wrapping_add(3 + removed_slot),
                    15 - removed_slot,
                );
                replacement = boxed(cursor);
                cursor = next;
            } else {
                // SAFETY: HAlloc reserved the array head and its size.
                unsafe { cursor.write(MAP_HEADER_HAMT_HEAD_ARRAY) };
                // SAFETY: both the original and new head have a size word.
                unsafe { cursor.wrapping_add(1).write(read_word(source, 1) - 1) };
                let next = hashmap_delete_copy(cursor.wrapping_add(2), source.wrapping_add(2), 16);
                // SAFETY: the saved hash nibble selects one of the 16 copied child slots.
                unsafe {
                    cursor
                        .wrapping_add(2 + removed_slot)
                        .write(replacement.tagged_word())
                };
                replacement = boxed(cursor);
                cursor = next;
            }
            continue;
        }

        let index = usize::try_from(stack.pop()).unwrap();
        let bit = u16::try_from(stack.pop()).unwrap();
        let count = usize::try_from(stack.pop()).unwrap();
        let bitmap = h.hamt_bitmap();
        if kind == 3 {
            let output = cursor;
            let removed = replacement.is_non_value();
            let out_bitmap = if removed { bitmap ^ bit } else { bitmap };
            // SAFETY: the deletion walk reserved this bitmap head.
            unsafe { output.write(header(3, out_bitmap)) };
            // SAFETY: both the original and the rebuilt head have a size word.
            unsafe { output.wrapping_add(1).write(read_word(source, 1) - 1) };
            let mut next =
                hashmap_delete_copy(output.wrapping_add(2), source.wrapping_add(2), index);
            if !removed {
                // SAFETY: the rebuilt head retains the slot for the replacement.
                unsafe { next.write(replacement.tagged_word()) };
                next = next.wrapping_add(1);
            }
            cursor = hashmap_delete_copy(next, source.wrapping_add(3 + index), count - index - 1);
            replacement = boxed(output);
            continue;
        }

        if replacement.is_non_value() {
            if count == 1 {
                continue;
            }
            if count == 2 {
                let other_index = 1 - index;
                let sibling = term_from_bits(read_word(source, 1 + other_index));
                if sibling.tagged_word() & 3 == 1 {
                    replacement = sibling;
                } else {
                    // SAFETY: the reserved block has room for a one-child bitmap node here.
                    unsafe { cursor.write(header(1, bitmap ^ bit)) };
                    // SAFETY: this is its one reserved child slot.
                    unsafe { cursor.wrapping_add(1).write(sibling.tagged_word()) };
                    replacement = boxed(cursor);
                    cursor = cursor.wrapping_add(2);
                }
                continue;
            }
            let out_bitmap = bitmap ^ bit;
            // SAFETY: the deletion walk reserved a bitmap word here.
            unsafe { cursor.write(header(1, out_bitmap)) };
            let next = hashmap_delete_copy(cursor.wrapping_add(1), source.wrapping_add(1), index);
            let next = hashmap_delete_copy(next, source.wrapping_add(2 + index), count - index - 1);
            replacement = boxed(cursor);
            cursor = next;
        } else {
            if replacement.tagged_word() & 3 == 1 && count == 1 {
                continue;
            }
            // SAFETY: the deletion walk reserved a node with the original child count.
            unsafe { cursor.write(h.bits()) };
            let next = hashmap_delete_copy(cursor.wrapping_add(1), source.wrapping_add(1), index);
            // SAFETY: the rebuilt node retains the reserved slot for the replacement.
            unsafe { next.write(replacement.tagged_word()) };
            let next = hashmap_delete_copy(
                next.wrapping_add(1),
                source.wrapping_add(2 + index),
                count - index - 1,
            );
            replacement = boxed(cursor);
            cursor = next;
        }
    }
    let end = start.wrapping_add(need_words);
    debug_assert!(cursor <= end);
    heap.hrelease(end, cursor);
    replacement
}

// Port of erts/emulator/beam/erl_map.c:3037-3178 (hashmap_delete child array copies), OTP-29.1.1.
#[inline(always)]
fn hashmap_delete_copy(dest: *mut u64, source: *const u64, count: usize) -> *mut u64 {
    for i in 0..count {
        // SAFETY: the deletion walk reserved these output slots, and each input word is a child.
        unsafe { dest.wrapping_add(i).write(read_word(source, i)) };
    }
    dest.wrapping_add(count)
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
        while i < n {
            if exact_eq(term_from_bits(read_word(ks, i)), key) {
                break;
            }
            // SAFETY: i < n in both the existing and reserved value arrays.
            unsafe { hp.wrapping_add(i).write(read_word(vs, i)) };
            i += 1;
        }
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
        while i < n && !exact_eq(term_from_bits(read_word(ks, i)), key) {
            // SAFETY: i < n in both the source and reserved value arrays.
            unsafe { hp.write(read_word(vs, 0)) };
            hp = hp.wrapping_add(1);
            vs = vs.wrapping_add(1);
            i += 1;
        }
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

/// Returns the address of a value in a live flatmap or HAMT.
// Port of erts/emulator/beam/erl_map.c:186-217 (erts_maps_get), OTP-29.1.1: only the HAMT arm
// hashes the key (`hashmap_make_hash`); the flatmap arm compares keys without hashing.
#[inline]
pub(crate) fn get_ptr(map: Term, key: Term, header: Header) -> Option<NonNull<Term>> {
    if header.map_kind() == 0 {
        flatmap_get_ptr(map, key)
    } else {
        hashmap_get_key_ptr(map, key)
    }
}

/// Hashes the key and searches the HAMT. Out of line: a boxed key needs a call to be hashed, and
/// the registers saved around it are not needed for a flatmap.
#[inline(never)]
fn hashmap_get_key_ptr(map: Term, key: Term) -> Option<NonNull<Term>> {
    hashmap_get_ptr(map, key, internal_hash(key))
}

/// The flatmap arm of `erts_maps_get`: a word compare for an immediate key, `EQ` otherwise.
// Port of erts/emulator/beam/erl_map.c:189-217 (erts_maps_get), OTP-29.1.1.
#[inline(never)]
pub(crate) fn flatmap_get_ptr(map: Term, key: Term) -> Option<NonNull<Term>> {
    // SAFETY: the caller checked that the term is a live flatmap.
    let ptr = unsafe { map.raw_ptr() };
    let n = usize::try_from(read_word(ptr, 1)).unwrap();
    if n == 0 {
        return None;
    }
    let keys_tuple = term_from_bits(read_word(ptr, 2));
    // SAFETY: the checked flatmap's key tuple is live for this lookup.
    let keys = unsafe { keys_tuple.raw_ptr() }.wrapping_add(1);
    let values = ptr.wrapping_add(3).cast::<Term>();
    if key.is_immed() {
        // Four keys a turn: with a branch of its own for each, the position of a key that is
        // looked up again and again is predicted, and a turn costs one bound check.
        let key = key.tagged_word();
        let found = |index: usize| NonNull::new(values.wrapping_add(index).cast_mut());
        let mut index = 0;
        while index + 4 <= n {
            if read_word(keys, index) == key {
                return found(index);
            }
            if read_word(keys, index + 1) == key {
                return found(index + 1);
            }
            if read_word(keys, index + 2) == key {
                return found(index + 2);
            }
            if read_word(keys, index + 3) == key {
                return found(index + 3);
            }
            index += 4;
        }
        while index < n {
            if read_word(keys, index) == key {
                return found(index);
            }
            index += 1;
        }
        None
    } else {
        flatmap_get_boxed_ptr(keys, values, n, key)
    }
}

/// The search for a key that is compared with `EQ`. Out of line, so that the search for an
/// immediate key, which calls nothing, saves no registers.
#[inline(never)]
fn flatmap_get_boxed_ptr(
    keys: *const u64,
    values: *const Term,
    n: usize,
    key: Term,
) -> Option<NonNull<Term>> {
    (0..n)
        .find(|&index| exact_eq(term_from_bits(read_word(keys, index)), key))
        .and_then(|index| NonNull::new(values.wrapping_add(index).cast_mut()))
}

/// The HAMT arm of `erts_maps_get` with the key's hash already computed.
// Port of erts/emulator/beam/erl_map.c:2424-2474 (erts_hashmap_get), OTP-29.1.1.
pub(crate) fn hashmap_get_ptr(map: Term, key: Term, mut hash: u64) -> Option<NonNull<Term>> {
    // SAFETY: callers checked that the term is a live HAMT head.
    let ptr = unsafe { map.raw_ptr() };
    let mut node_ptr = ptr.wrapping_add(1);
    let mut node_header = Header::from_bits(read_word(ptr, 0));
    loop {
        let bitmap = node_header.hamt_bitmap();
        let mut index = usize::try_from(hash & 0xf).unwrap();
        if bitmap != u16::MAX {
            let bit = 1_u16 << index;
            if bitmap & bit == 0 {
                return None;
            }
            index = (bitmap & (bit - 1)).count_ones() as usize;
        }
        let child = term_from_bits(read_word(node_ptr, index + 1));
        if child.tagged_word() & 3 == 1 {
            // SAFETY: the list child is a live two-word leaf.
            let pair = unsafe { child.raw_ptr() };
            return if exact_eq(term_from_bits(read_word(pair, 0)), key) {
                leaf_value(pair)
            } else {
                None
            };
        }

        hash >>= 4;
        // SAFETY: a non-leaf child is a live boxed node.
        node_ptr = unsafe { child.raw_ptr() };
        node_header = Header::from_bits(read_word(node_ptr, 0));
        if node_header.thing_subtag() == 0 {
            let arity = node_header.arityval();
            for index in 0..arity {
                let leaf = term_from_bits(read_word(node_ptr, index + 1));
                // SAFETY: every collision tuple slot holds a live two-word leaf.
                let pair = unsafe { leaf.raw_ptr() };
                if exact_eq(term_from_bits(read_word(pair, 0)), key) {
                    return leaf_value(pair);
                }
            }
            return None;
        }
    }
}

/// The value slot of the `[Key | Value]` leaf at `pair`.
#[inline(always)]
fn leaf_value(pair: *const u64) -> Option<NonNull<Term>> {
    NonNull::new(pair.wrapping_add(1).cast_mut().cast())
}

/// Copies the term at a pointer returned by [`get_ptr`].
pub(crate) fn read_get_ptr(value: NonNull<Term>) -> Term {
    // SAFETY: `get_ptr` returns a value slot inside the still-live input map.
    unsafe { value.read() }
}

/// Cursor over HAMT child words, matching the advancing `Eterm*` cursors in
/// `hashmap_merge`.
// Port of erts/emulator/beam/erl_map.c:1615-1804 (hashmap_merge), OTP-29.1.1.
#[derive(Clone, Copy)]
pub(crate) struct HamtCursor {
    at: *const Term,
}

// SAFETY: once a stack can be saved, its cursors point only into process-owned, non-moving HAMT
// nodes. A trapped merge disables GC until it resumes or is destroyed.
unsafe impl Send for HamtCursor {}
// SAFETY: shared cursors only read immutable map words; cursor advancement requires `&mut self`.
unsafe impl Sync for HamtCursor {}

impl HamtCursor {
    /// Root source word. Recurse opens both heads before the stack can be saved.
    #[inline(always)]
    pub(crate) fn from_root(word: &Term) -> Self {
        Self {
            at: std::ptr::from_ref(word),
        }
    }

    /// Read the boxed header and put the cursor on the first child word.
    // Port of erts/emulator/beam/erl_map.c:1640-1662 (hashmap_merge), OTP-29.1.1.
    #[inline(always)]
    pub(crate) fn open_node(&mut self, node: Term) -> Header {
        // SAFETY: recurse distinguishes leaves before opening a live boxed HAMT node.
        let header = unsafe { node.raw_ptr() };
        self.at = header.wrapping_add(1).cast();
        Header::from_bits(read_word(header, 0))
    }

    /// Read the current child without a per-step slice bounds check.
    #[inline(always)]
    pub(crate) fn current(self) -> Term {
        // SAFETY: the source points to a root argument or a child slot in a live HAMT node.
        // The process heap does not move those nodes until the merge completes.
        unsafe { self.at.read() }
    }

    /// Read and advance one child, as `*srcA++` / `*srcB++` do in erts.
    #[inline(always)]
    pub(crate) fn next(&mut self) -> Term {
        let value = self.current();
        self.at = self.at.wrapping_add(1);
        value
    }

    /// Advance over the paired child after a recursive merge.
    #[inline(always)]
    pub(crate) fn advance(&mut self) {
        self.at = self.at.wrapping_add(1);
    }
}

/// Merge exactly ordered leaves after all hash bits have been used.
// Port of erts/emulator/beam/erl_map.c:1510-1555 (merge_collision_node), OTP-29.1.1.
#[inline(never)]
pub(crate) fn merge_collision_node<H: HeapAlloc + ?Sized>(
    mut src_a: HamtCursor,
    mut sz_a: usize,
    mut src_b: HamtCursor,
    mut sz_b: usize,
    map_size: &mut usize,
    heap: &mut H,
) -> Term {
    debug_assert!(sz_a >= 1 && sz_b >= 1);
    let mut arity = sz_a + sz_b;
    let node = heap.alloc_halloc(1 + arity);
    let mut hp = node.wrapping_add(1);
    let end = hp.wrapping_add(arity);
    while sz_a != 0 && sz_b != 0 {
        let a = src_a.current();
        let b = src_b.current();
        // SAFETY: the left collision cursor points to a live list leaf.
        let pair_a = unsafe { a.raw_ptr() };
        let key_a = term_from_bits(read_word(pair_a, 0));
        // SAFETY: the right collision cursor points to a live list leaf.
        let pair_b = unsafe { b.raw_ptr() };
        let key_b = term_from_bits(read_word(pair_b, 0));
        let order = arinsal_term::cmp_exact(key_a, key_b);
        if order < 0 {
            // SAFETY: the reservation includes every left and right leaf.
            unsafe { hp.write(a.tagged_word()) };
            src_a.advance();
            sz_a -= 1;
        } else {
            // SAFETY: the reservation includes every left and right leaf.
            unsafe { hp.write(b.tagged_word()) };
            src_b.advance();
            sz_b -= 1;
            if order == 0 {
                src_a.advance();
                sz_a -= 1;
                arity -= 1;
                *map_size -= 1;
            }
        }
        hp = hp.wrapping_add(1);
    }
    debug_assert!(arity >= 2);
    for _ in 0..sz_a {
        // SAFETY: the remaining left leaves fit in the reserved tuple tail.
        unsafe { hp.write(src_a.next().tagged_word()) };
        hp = hp.wrapping_add(1);
    }
    for _ in 0..sz_b {
        // SAFETY: the remaining right leaves fit in the reserved tuple tail.
        unsafe { hp.write(src_b.next().tagged_word()) };
        hp = hp.wrapping_add(1);
    }
    heap.hrelease(end, hp);
    // SAFETY: releasing the unused tail leaves the reserved arity word intact.
    unsafe { node.write((arity as u64) << 6) };
    boxed(node)
}

/// One level of the parallel HAMT walk, initialized in the order of the merge labels.
// Port of erts/emulator/beam/erl_map.c:1467-1476 (HashmapMergePStackType), OTP-29.1.1.
#[derive(Clone, Copy)]
#[repr(C)]
pub struct HashmapMergeFrame {
    nodes: [MaybeUninit<Term>; 2],
    pub(crate) src_a: HamtCursor,
    pub(crate) src_b: HamtCursor,
    pub(crate) abm: MaybeUninit<u32>,
    pub(crate) bbm: MaybeUninit<u32>,
    pub(crate) rbm: MaybeUninit<u32>,
    /// `&1`: unique A content in this node, `&2`: unique B content.
    pub(crate) mix: i32,
    ix: MaybeUninit<i32>,
    children: [MaybeUninit<u64>; 16],
}

/// `PSTACK_TOP` after a `PSTACK_POP` in `merge_nodes`.
// Port of erts/emulator/beam/erl_map.c (hashmap_merge, `sp = PSTACK_POP(s)`), OTP-29.1.1.
#[inline(always)]
pub(crate) fn top_frame<'s, const N: usize>(
    stack: &'s mut PStack<'_, HashmapMergeFrame, N>,
) -> &'s mut HashmapMergeFrame {
    // SAFETY: the merge pops only while `ctx.lvl > 0`, so the parent frame pushed at the bit
    // clash is still on the stack; restore leaves the saved stack's top frame in place.
    unsafe { stack.top_unchecked() }
}

impl HashmapMergeFrame {
    /// Both cursors, one word at a time. `next` stores one of the two; joined into one vector
    /// load they would have to wait for that store to leave the store buffer (`alloc_node`).
    #[inline(always)]
    pub(crate) fn sources(&self) -> [HamtCursor; 2] {
        // SAFETY: both fields are initialized for as long as the frame exists.
        [&self.src_a, &self.src_b].map(|src| unsafe { std::ptr::from_ref(src).read_volatile() })
    }

    /// Advance both cursors over the child pair a recursive merge has finished.
    #[inline(always)]
    pub(crate) fn advance_sources(&mut self) {
        let [mut src_a, mut src_b] = self.sources();
        src_a.advance();
        src_b.advance();
        self.src_a = src_a;
        self.src_b = src_b;
    }

    /// Initialize the three fields set by `PSTACK_PUSH` at a bit clash.
    #[inline(always)]
    pub(crate) fn new(src_a: HamtCursor, src_b: HamtCursor) -> Self {
        Self {
            nodes: [MaybeUninit::uninit(); 2],
            src_a,
            src_b,
            abm: MaybeUninit::uninit(),
            bbm: MaybeUninit::uninit(),
            rbm: MaybeUninit::uninit(),
            mix: 0,
            ix: MaybeUninit::uninit(),
            children: [MaybeUninit::uninit(); 16],
        }
    }

    /// Store the input nodes at the `recurse` label.
    #[inline(always)]
    pub(crate) fn set_nodes(&mut self, node_a: Term, node_b: Term) {
        self.nodes = [MaybeUninit::new(node_a), MaybeUninit::new(node_b)];
    }

    /// Input nodes already read by `recurse`.
    #[inline(always)]
    pub(crate) fn nodes(&self) -> [Term; 2] {
        // SAFETY: root setup or the recurse label initialized both nodes.
        unsafe { self.nodes.map(|node| node.assume_init()) }
    }

    /// The input nodes' bitmaps.
    #[inline(always)]
    pub(crate) fn bitmaps(&self) -> (u32, u32) {
        // SAFETY: recurse initialized the left bitmap before merging children.
        let abm = unsafe { self.abm.assume_init() };
        // SAFETY: recurse initialized the right bitmap before merging children.
        let bbm = unsafe { self.bbm.assume_init() };
        (abm, bbm)
    }

    /// Start building the output node from the union of its input bitmaps.
    #[inline(always)]
    pub(crate) fn start_children(&mut self) {
        let (abm, bbm) = self.bitmaps();
        self.ix.write(0);
        self.rbm.write(abm | bbm);
    }

    /// Bitmap of children the merge has yet to visit.
    #[inline(always)]
    pub(crate) fn pending(&self) -> u32 {
        // SAFETY: merge_nodes initialized rbm before this frame began accepting children.
        unsafe { self.rbm.assume_init() }
    }

    /// Store one child selected by the frame's pending bitmap.
    #[inline(always)]
    pub(crate) fn append_child(&mut self, value: u64) {
        // SAFETY: start_children initialized ix before the first append.
        let ix = unsafe { self.ix.assume_init_mut() };
        // SAFETY: each append consumes a bit from the at most sixteen-bit child union.
        unsafe {
            self.children
                .as_mut_ptr()
                .wrapping_add(*ix as usize)
                .write(std::mem::MaybeUninit::new(value));
        }
        *ix += 1;
    }

    /// Allocate the mixed node and copy the initialized child words once.
    // Port of erts/emulator/beam/erl_map.c:1779-1794 (hashmap_merge), OTP-29.1.1.
    #[inline(always)]
    pub(crate) fn alloc_node<H: HeapAlloc + ?Sized>(
        &self,
        level: usize,
        size: usize,
        heap: &mut H,
    ) -> Term {
        use crate::merge::{HALLOC_EXTRA, HEAD_ARRAY, HEAD_BITMAP, NODE_BITMAP};

        let (abm, bbm) = self.bitmaps();
        #[expect(
            clippy::cast_possible_truncation,
            reason = "erl_map.h MAKE_MAP_HEADER casts the Uint32 abm | bbm union to Uint16"
        )]
        let bitmap = (abm | bbm) as u16;
        // SAFETY: start_children initialized ix before the merge appended the children.
        let count = unsafe { self.ix.assume_init() } as usize;
        debug_assert_eq!(count, bitmap.count_ones() as usize);
        let (node, children) = if level == 0 {
            let node = heap.alloc_halloc_with_extra(2 + count, HALLOC_EXTRA);
            let header_type = if count == 16 { HEAD_ARRAY } else { HEAD_BITMAP };
            // SAFETY: HAllocX reserved the head's header and size before its children.
            unsafe { node.write(crate::header(header_type, bitmap)) };
            // SAFETY: the head's size word is the second word of that reservation.
            unsafe { node.wrapping_add(1).write(size as u64) };
            (node, node.wrapping_add(2))
        } else {
            let node = heap.alloc_halloc_with_extra(1 + count, HALLOC_EXTRA);
            // SAFETY: HAllocX reserved the bitmap header before its children.
            unsafe { node.write(crate::header(NODE_BITMAP, bitmap)) };
            (node, node.wrapping_add(1))
        };
        // `append_child` has just stored these words one by one. A vector load over several of
        // them waits until all have left the store buffer; a word load is served from it. The
        // volatile read keeps the compiler from joining the loop into the memcpy of erts.
        let from = self.children.as_ptr().cast::<u64>();
        for index in 0..count {
            // SAFETY: the first count children are initialized.
            let child = unsafe { from.wrapping_add(index).read_volatile() };
            // SAFETY: the output has count slots, disjoint from the frame.
            unsafe { children.wrapping_add(index).write(child) };
        }
        boxed(node)
    }
}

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

/// Port of erts/emulator/beam/erl_map.h:96 (MAP_SMALL_MAP_LIMIT), OTP-29.1.1.
const MAP_SMALL_MAP_LIMIT: i32 = 32;
/// Port of erts/emulator/beam/erl_map.c:3631 (PATH_ELEM_SIZE), OTP-29.1.1.
const PATH_ELEM_SIZE: u32 = 4;
/// Port of erts/emulator/beam/erl_map.c:3634 (PATH_ELEMS_PER_DIGIT), OTP-29.1.1.
const PATH_ELEMS_PER_DIGIT: usize = 16;
/// Port of erts/emulator/beam/erl_map.c:3660 (ORDERED_ITER_FACTOR), OTP-29.1.1.
const ORDERED_ITER_FACTOR: i32 = 32;
/// Port of erts/emulator/beam/erl_map.h:213-216 (HAMT_SUBTAG_*), OTP-29.1.1.
const HAMT_SUBTAG_NODE_BITMAP: u64 = 0x6c;
const HAMT_SUBTAG_HEAD_ARRAY: u64 = 0xac;
const HAMT_SUBTAG_HEAD_BITMAP: u64 = 0xec;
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
