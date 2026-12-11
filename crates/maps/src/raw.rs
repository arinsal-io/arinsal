//! Port of `erts/emulator/beam/erl_map.c` and `jit/beam_jit_common.cpp`, OTP-29.1.1.

use crate::{
    FLATMAP_HEADER_WORDS, MAP, MAP_HEADER_FLATMAP, MapError, MapResult, NONE, POS_BIG_SUBTAG, bits,
    boxed, cmp_flatmap_keys, cons, exact_cmp, header, term,
};
use arinsal_term::raw::estack::ErtsEStack;
use arinsal_term::raw::pstack::PStack;
use arinsal_term::raw::{DEF_WSTACK_SIZE, WStackDefault, WordStack};
use arinsal_term::{ExitMode, erts_exit};
use arinsal_term::{Header, HeapAlloc, MAX_SMALL, Term, atoms, exact_eq, internal_hash};
use std::mem::MaybeUninit;

/// Reserve uninitialized words for a flatmap.
// Port of erts/emulator/beam/erl_map.c (hashmap_from_validated_list, hashmap_delete), OTP-29.1.1.
#[inline(always)]
pub(crate) fn produce<H: HeapAlloc + ?Sized>(
    heap: &mut H,
    words: usize,
) -> (&mut [MaybeUninit<u64>], *mut u64) {
    let ptr = heap.alloc_halloc(words);
    // SAFETY: HAlloc reserves exclusive, word-aligned storage. The heap stays borrowed while
    // the slice is used and its slots may be uninitialized.
    let slots = unsafe { std::slice::from_raw_parts_mut(ptr.cast::<MaybeUninit<u64>>(), words) };
    (slots, ptr)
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
) -> MapResult<Term> {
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
) -> MapResult<Term> {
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
        return Err(MapError::Badkey(key));
    }
    if size == 0 {
        // We are putting the same key-value.
        return Ok(map);
    }
    // We are putting a new value (under a new or existing key).
    let hp = heap.alloc_halloc(size);
    Ok(erts_hashmap_insert_up(hp, key, value, upsz, &mut stack))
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

    // SAFETY: the walk follows pointers of live HAMT nodes; nothing allocates or collects.
    unsafe {
        'unroll: {
            let ckey = 'subnodes: loop {
                match bits(node) & 3 {
                    // LEAF NODE [K|V]
                    1 => {
                        let ptr = node.raw_ptr();
                        let ckey = term(*ptr);
                        if exact_eq(ckey, key) {
                            if *ptr.add(1) == bits(value) {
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
                        let ptr = node.raw_ptr();
                        let hdr = *ptr;
                        match hdr & HEADER_MAP_SUBTAG_MASK {
                            HAMT_SUBTAG_HEAD_ARRAY => {
                                let ix = hashmap_index(hx);
                                hx >>= 4;
                                lvl += 1;
                                size += HAMT_HEAD_ARRAY_SZ;
                                sp.push2(u64::from(ix), bits(node));
                                node = term(*ptr.add(ix as usize + 2));
                            }
                            HAMT_SUBTAG_NODE_BITMAP => {
                                let hval = Header::from_bits(hdr).hamt_bitmap();
                                let ix = hashmap_index(hx);
                                let bp = 1_u16 << ix;
                                let (slot, n) = if hval == 0xffff {
                                    (ix, 16)
                                } else {
                                    (hashmap_bitcount(hval & (bp - 1)), hashmap_bitcount(hval))
                                };
                                sp.push4(u64::from(n), u64::from(bp), u64::from(slot), bits(node));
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
                                node = term(*ptr.add(slot as usize + 1));
                                size += 1 + n as usize;
                            }
                            HAMT_SUBTAG_HEAD_BITMAP => {
                                let hval = Header::from_bits(hdr).hamt_bitmap();
                                let ix = hashmap_index(hx);
                                let bp = 1_u16 << ix;
                                let slot = hashmap_bitcount(hval & (bp - 1));
                                let n = hashmap_bitcount(hval);
                                sp.push4(u64::from(n), u64::from(bp), u64::from(slot), bits(node));
                                // occupied
                                if bp & hval != 0 {
                                    hx >>= 4;
                                    lvl += 1;
                                    node = term(*ptr.add(slot as usize + 2));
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
                                let n = Header::from_bits(hdr).arityval();
                                let mut slot = 0;
                                while slot < n {
                                    let kv = term(*ptr.add(1 + slot)).raw_ptr();
                                    let c = exact_cmp(key, term(*kv), false);
                                    if c == 0 {
                                        if *kv.add(1) == bits(value) {
                                            *sz = 0;
                                            return true;
                                        }
                                        *update_size = 0;
                                        size += 1 + n;
                                        sp.push3(slot as u64, 0, bits(node));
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
                                sp.push3(slot as u64, 1, bits(node));
                                break 'unroll;
                            }
                        }
                    }
                    _ => bad_primary_tag(bits(node)),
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
                        sp.push4(u64::from(cix), u64::from(ix), 0, bits(node));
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
            sp.push2(1, bits(node));
        }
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
    // SAFETY: `hp` has room for every word written (the sizes counted in the down walk), and
    // the source nodes pushed on the stack stay live.
    unsafe {
        let mut res = cons(hp);
        *hp = bits(key);
        *hp.add(1) = bits(value);
        hp = hp.add(2);

        loop {
            let node = sp.pop();
            // Header words on the stack stand for fresh subnodes: `fake` takes the place of the
            // source node, as erts does with `make_boxed(&fake)`.
            let fake = node;
            match node & 3 {
                1 => {
                    let nhp = hp;
                    let is_collision_node = sp.pop() != 0;
                    let leaf = term(node);
                    if is_collision_node {
                        *hp = 2 << 6;
                        hp = hp.add(1);
                        if exact_cmp(key, term(*leaf.raw_ptr()), false) < 0 {
                            *hp = bits(res);
                            *hp.add(1) = node;
                        } else {
                            *hp = node;
                            *hp.add(1) = bits(res);
                        }
                        hp = hp.add(2);
                        res = boxed(nhp);
                        if sp.is_empty() {
                            return res;
                        }
                        continue;
                    }
                    let ix = sp.pop();
                    let cix = sp.pop();
                    *hp = header(1, (1_u16 << ix) | (1_u16 << cix));
                    hp = hp.add(1);
                    if ix < cix {
                        *hp = bits(res);
                        *hp.add(1) = node;
                    } else {
                        *hp = node;
                        *hp.add(1) = bits(res);
                    }
                    hp = hp.add(2);
                    res = boxed(nhp);
                }
                0 | 2 => {
                    let mut ptr: *const u64 = if node & 3 == 0 {
                        // subnodes, fake it
                        std::ptr::addr_of!(fake)
                    } else {
                        term(node).raw_ptr()
                    };
                    let hdr = *ptr;
                    let nhp = hp;
                    match hdr & HEADER_MAP_SUBTAG_MASK {
                        HAMT_SUBTAG_HEAD_ARRAY => {
                            let slot = usize::try_from(sp.pop()).unwrap();
                            let mut n = HAMT_HEAD_ARRAY_SZ - 2;
                            *hp = MAP_HEADER_HAMT_HEAD_ARRAY;
                            hp = hp.add(1);
                            ptr = ptr.add(1);
                            *hp = (*ptr).wrapping_add(update_size);
                            hp = hp.add(1);
                            ptr = ptr.add(1);
                            while n > 0 {
                                n -= 1;
                                *hp = *ptr;
                                hp = hp.add(1);
                                ptr = ptr.add(1);
                            }
                            *nhp.add(slot + 2) = bits(res);
                            res = boxed(nhp);
                        }
                        HAMT_SUBTAG_NODE_BITMAP | HAMT_SUBTAG_HEAD_BITMAP => {
                            let is_head = hdr & HEADER_MAP_SUBTAG_MASK == HAMT_SUBTAG_HEAD_BITMAP;
                            let mut slot = usize::try_from(sp.pop()).unwrap();
                            let bp = u16::try_from(sp.pop()).unwrap();
                            let mut n = usize::try_from(sp.pop()).unwrap();
                            let hval = Header::from_bits(hdr).hamt_bitmap();
                            *hp = header(if is_head { 3 } else { 1 }, hval | bp);
                            hp = hp.add(1);
                            ptr = ptr.add(1);
                            if is_head {
                                *hp = (*ptr).wrapping_add(update_size);
                                hp = hp.add(1);
                                ptr = ptr.add(1);
                            }
                            n -= slot;
                            while slot > 0 {
                                slot -= 1;
                                *hp = *ptr;
                                hp = hp.add(1);
                                ptr = ptr.add(1);
                            }
                            *hp = bits(res);
                            hp = hp.add(1);
                            if hval & bp != 0 {
                                ptr = ptr.add(1);
                                n -= 1;
                            }
                            while n > 0 {
                                n -= 1;
                                *hp = *ptr;
                                hp = hp.add(1);
                                ptr = ptr.add(1);
                            }
                            if is_head && (hval | bp) == 0xffff {
                                *nhp = MAP_HEADER_HAMT_HEAD_ARRAY;
                            }
                            res = boxed(nhp);
                        }
                        _ => {
                            // collision node: is_arity_value(hdr)
                            let mut n = Header::from_bits(hdr).arityval();
                            let is_insert = sp.pop() != 0;
                            let slot = usize::try_from(sp.pop()).unwrap();
                            n += usize::from(is_insert);
                            *hp = (n as u64) << 6;
                            hp = hp.add(1);
                            ptr = ptr.add(1);
                            let mut ix = 0;
                            while ix < slot {
                                ix += 1;
                                *hp = *ptr;
                                hp = hp.add(1);
                                ptr = ptr.add(1);
                            }
                            *hp = bits(res);
                            hp = hp.add(1);
                            ix += 1;
                            if !is_insert {
                                ptr = ptr.add(1);
                            }
                            while ix < n {
                                ix += 1;
                                *hp = *ptr;
                                hp = hp.add(1);
                                ptr = ptr.add(1);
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
        let mut keys = unsafe { term(read_word(mp, 2)).raw_ptr() }.wrapping_add(1);
        let mut values = mp.wrapping_add(FLATMAP_HEADER_WORDS).cast::<Term>();
        while size != 0 {
            if exact_eq(term(read_word(fs, 0)), term(read_word(keys, 0))) {
                put_term_reg(read_get_ptr(values), read_word(fs, 1), reg, stack);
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
        let key = term(read_word(fs, 0));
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
    // SAFETY: each cursor stays within its live map array or loader triplets.
    unsafe { words.add(index).read() }
}

// Port of erts/emulator/beam/beam_common.h:135-149 (PUT_TERM_REG), OTP-29.1.1.
#[inline(always)]
fn put_term_reg(value: Term, descriptor: u64, reg: *mut Term, stack: *mut Term) {
    const LOADER_X_REG: u64 = 0x3;
    const LOADER_Y_REG: u64 = 0x7;
    let index = usize::try_from(descriptor >> 4).unwrap();
    // SAFETY: the loader encodes the destination as an in-bounds X or Y register.
    unsafe {
        match descriptor & 0xf {
            LOADER_X_REG => reg.add(index).write(value),
            LOADER_Y_REG => stack.add(index).write(value),
            _ => debug_assert!(false, "invalid map element destination"),
        }
    }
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
    match map.header() {
        Some(header) if header & 0xff == MAP => {}
        Some(header) if header & 63 == MAP => return hashmap_insert(map, key, value, true, heap),
        _ => return Err(MapError::Badmap(map)),
    }
    // SAFETY: the header selects a live flatmap. HAlloc reserves the header and every value
    // slot without collecting, so the source and destination stay live and disjoint.
    unsafe {
        let mp = map.raw_ptr();
        let n = usize::try_from(*mp.add(1)).unwrap();
        if n == 0 {
            return Err(MapError::Badkey(key));
        }
        let keys = *mp.add(2);
        let ks = term(keys).raw_ptr().add(1);
        let mut vs = mp.add(FLATMAP_HEADER_WORDS);
        let need = FLATMAP_HEADER_WORDS + n;
        let start = heap.alloc_halloc(need);
        *start = MAP_HEADER_FLATMAP;
        *start.add(1) = n as u64;
        *start.add(2) = keys;
        let mut hp = start.add(FLATMAP_HEADER_WORDS);

        let mut i = 0;
        if key.is_immed() {
            while i < n && *ks.add(i) != bits(key) {
                *hp = *vs;
                hp = hp.add(1);
                vs = vs.add(1);
                i += 1;
            }
        } else {
            while i < n && !exact_eq(term(*ks.add(i)), key) {
                *hp = *vs;
                hp = hp.add(1);
                vs = vs.add(1);
                i += 1;
            }
        }
        if i == n {
            heap.hrelease(start.add(need), start);
            return Err(MapError::Badkey(key));
        }
        if *vs == bits(value) {
            heap.hrelease(start.add(need), start);
            return Ok(map);
        }
        *hp = bits(value);
        i += 1;
        if i < n {
            std::ptr::copy_nonoverlapping(vs.add(1), hp.add(1), n - i);
        }
        Ok(boxed(start))
    }
}

/// Returns the address of a value in a live flatmap or HAMT.
// Port of erts/emulator/beam/erl_map.c:186-217 (erts_maps_get), OTP-29.1.1: only the HAMT arm
// hashes the key (`hashmap_make_hash`); the flatmap arm compares keys without hashing.
pub(crate) fn get_ptr(map: Term, key: Term) -> Option<*const Term> {
    // SAFETY: callers checked that `map` is a live map.
    let header = unsafe { map.raw_ptr().read() };
    if header & 0xc0 == 0 {
        flatmap_get_ptr(map, key)
    } else {
        hashmap_get_ptr(map, key, internal_hash(key))
    }
}

/// The flatmap arm of `erts_maps_get`: a word compare for an immediate key, `EQ` otherwise.
// Port of erts/emulator/beam/erl_map.c:189-217 (erts_maps_get), OTP-29.1.1.
#[inline(never)]
pub(crate) fn flatmap_get_ptr(map: Term, key: Term) -> Option<*const Term> {
    // SAFETY: callers checked that `map` is a live flatmap; its key tuple and value slots remain
    // allocated until the owning process performs a moving collection.
    unsafe {
        let ptr = map.raw_ptr();
        let n = usize::try_from(*ptr.add(1)).unwrap();
        if n == 0 {
            return None;
        }
        let keys = term(*ptr.add(2)).raw_ptr().add(1);
        let values = ptr.add(3).cast::<Term>();
        if key.is_immed() {
            let key = key.raw_bits();
            for index in 0..n {
                if *keys.add(index) == key {
                    return Some(values.add(index));
                }
            }
        } else {
            for index in 0..n {
                if exact_eq(term(*keys.add(index)), key) {
                    return Some(values.add(index));
                }
            }
        }
        None
    }
}

/// The HAMT arm of `erts_maps_get` with the key's hash already computed.
// Port of erts/emulator/beam/erl_map.c:2424-2474 (erts_hashmap_get), OTP-29.1.1.
pub(crate) fn hashmap_get_ptr(map: Term, key: Term, mut hash: u64) -> Option<*const Term> {
    // SAFETY: callers checked that `map` is a live HAMT; its nodes remain allocated until the
    // owning process performs a moving collection.
    unsafe {
        let ptr = map.raw_ptr();
        let mut node_ptr = ptr.add(1);
        let mut node_header = ptr.read();
        loop {
            let bitmap = Header::from_bits(node_header).hamt_bitmap();
            let mut index = usize::try_from(hash & 0xf).unwrap();
            if bitmap != u16::MAX {
                let bit = 1_u16 << index;
                if bitmap & bit == 0 {
                    return None;
                }
                index = (bitmap & (bit - 1)).count_ones() as usize;
            }
            let child = term(*node_ptr.add(index + 1));
            if bits(child) & 3 == 1 {
                let pair = child.raw_ptr();
                return exact_eq(term(*pair), key).then_some(pair.add(1).cast());
            }

            hash >>= 4;
            node_ptr = child.raw_ptr();
            node_header = *node_ptr;
            if node_header & 63 == 0 {
                let arity = Header::from_bits(node_header).arityval();
                for index in 0..arity {
                    let pair = term(*node_ptr.add(index + 1)).raw_ptr();
                    if exact_eq(term(*pair), key) {
                        return Some(pair.add(1).cast());
                    }
                }
                return None;
            }
        }
    }
}

/// Copies the term at a pointer returned by [`get_ptr`].
pub(crate) fn read_get_ptr(value: *const Term) -> Term {
    // SAFETY: `get_ptr` returns a value slot inside the still-live input map.
    unsafe { value.read() }
}

/// Cursor over HAMT child words, matching the advancing `Eterm*` cursors in
/// `hashmap_merge`.
// Port of erts/emulator/beam/erl_map.c:1615-1804 (hashmap_merge), OTP-29.1.1.
#[derive(Clone, Copy)]
pub(crate) struct HamtCursor {
    at: *const u64,
}

// SAFETY: once a stack can be saved, its cursors point only into process-owned, non-moving HAMT
// nodes. A trapped merge disables GC until it resumes or is destroyed.
unsafe impl Send for HamtCursor {}
// SAFETY: shared cursors only read immutable map words; cursor advancement requires `&mut self`.
unsafe impl Sync for HamtCursor {}

impl HamtCursor {
    /// Root source word. Recurse opens both heads before the stack can be saved.
    #[inline(always)]
    pub(crate) fn from_root(word: &u64) -> Self {
        Self {
            at: std::ptr::from_ref(word),
        }
    }

    /// Read the boxed header and put the cursor on the first child word.
    // Port of erts/emulator/beam/erl_map.c:1640-1662 (hashmap_merge), OTP-29.1.1.
    #[inline(always)]
    pub(crate) fn open_node(&mut self, node: Term) -> u64 {
        // SAFETY: recurse distinguishes leaves before opening a live boxed HAMT node.
        // The header can be followed by the head's size word and its children.
        unsafe {
            let header = node.raw_ptr();
            self.at = header.add(1);
            header.read()
        }
    }

    /// Read the current child without a per-step slice bounds check.
    #[inline(always)]
    pub(crate) fn current(self) -> Term {
        // SAFETY: the source points to a root argument or a child slot in a live HAMT node.
        // The process heap does not move those nodes until the merge completes.
        term(unsafe { self.at.read() })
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
    // SAFETY: both sources have the requested number of live leaf slots. Every store is
    // inside the reserved tuple, and the unused tail is released before returning it.
    unsafe {
        let mut hp = node.add(1);
        let end = hp.add(arity);
        while sz_a != 0 && sz_b != 0 {
            let a = src_a.current();
            let b = src_b.current();
            let key_a = term(a.raw_ptr().read());
            let key_b = term(b.raw_ptr().read());
            let order = arinsal_term::cmp_exact(key_a, key_b);
            if order < 0 {
                hp.write(bits(a));
                src_a.advance();
                sz_a -= 1;
            } else {
                hp.write(bits(b));
                src_b.advance();
                sz_b -= 1;
                if order == 0 {
                    src_a.advance();
                    sz_a -= 1;
                    arity -= 1;
                    *map_size -= 1;
                }
            }
            hp = hp.add(1);
        }
        debug_assert!(arity >= 2);
        for _ in 0..sz_a {
            hp.write(bits(src_a.next()));
            hp = hp.add(1);
        }
        for _ in 0..sz_b {
            hp.write(bits(src_b.next()));
            hp = hp.add(1);
        }
        heap.hrelease(end, hp);
        node.write((arity as u64) << 6);
        boxed(node)
    }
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
        // SAFETY: recurse writes both bitmaps for a non-collision frame before merging children.
        unsafe { (self.abm.assume_init(), self.bbm.assume_init()) }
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
        // SAFETY: `hashmap_merge` consumes at most the sixteen bits in a HAMT bitmap, so
        // ix is initialized and within the output array when appending a child.
        unsafe {
            let ix = self.ix.assume_init_mut();
            self.children
                .as_mut_ptr()
                .add(*ix as usize)
                .write(std::mem::MaybeUninit::new(value));
            *ix += 1;
        }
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
        let bitmap = u16::try_from(abm | bbm).unwrap();
        // SAFETY: merge_nodes initializes ix and appends exactly ix children in bitmap order.
        // HAllocX reserves a disjoint destination with room for its header, optional size,
        // and all ix children, without moving the process heap.
        unsafe {
            let count = self.ix.assume_init() as usize;
            debug_assert_eq!(count, bitmap.count_ones() as usize);
            let (node, children) = if level == 0 {
                let node = heap.alloc_halloc_with_extra(2 + count, HALLOC_EXTRA);
                let header_type = if count == 16 { HEAD_ARRAY } else { HEAD_BITMAP };
                node.write(crate::header(header_type, bitmap));
                node.add(1).write(size as u64);
                (node, node.add(2))
            } else {
                let node = heap.alloc_halloc_with_extra(1 + count, HALLOC_EXTRA);
                node.write(crate::header(NODE_BITMAP, bitmap));
                (node, node.add(1))
            };
            std::ptr::copy_nonoverlapping(self.children.as_ptr().cast::<u64>(), children, count);
            boxed(node)
        }
    }
}

// Port of erts/emulator/beam/erl_map.c:367-472 (flatmap_from_validated_list), OTP-29.1.1.
pub(crate) fn flatmap_from_validated_list<H: HeapAlloc + ?Sized>(
    allocated: usize,
    pairs: impl Iterator<Item = (Term, Term)>,
    heap: &mut H,
) -> Term {
    if allocated == 0 {
        return crate::empty_flatmap(heap);
    }

    let words = 3 + 1 + 2 * allocated;
    let ptr = heap.alloc_halloc(words);
    // SAFETY: HAlloc reserved the complete flatmap block, and the iterator and comparator
    // do not allocate or move this heap block until construction completes.
    unsafe {
        let tuple_arity = ptr;
        let ks = ptr.add(1);
        let mp = ks.add(allocated);
        let vs = mp.add(3);
        tuple_arity.write(bits(term((allocated as u64) << 6)));
        mp.write(bits(term(MAP_HEADER_FLATMAP)));
        mp.add(1).write(bits(term(allocated as u64)));
        mp.add(2).write(bits(term(ptr as u64 | 2)));

        let mut pairs = pairs;
        let (key, value) = pairs
            .next()
            .expect("validated list length matches the iterator");
        ks.write(bits(key));
        vs.write(bits(value));
        let mut size = 1usize;
        let mut unused_size = 0usize;
        let mut comparison = 0;

        for (key, value) in pairs {
            let mut idx = size;
            while idx > 0 {
                comparison = cmp_flatmap_keys(key, term(*ks.add(idx - 1)));
                if comparison >= 0 {
                    break;
                }
                idx -= 1;
            }
            if comparison == 0 {
                ks.add(idx - 1).write(bits(key));
                vs.add(idx - 1).write(bits(value));
                unused_size += 1;
            } else {
                let mut i = size;
                while i > idx {
                    ks.add(i).write(*ks.add(i - 1));
                    vs.add(i).write(*vs.add(i - 1));
                    i -= 1;
                }
                ks.add(idx).write(bits(key));
                vs.add(idx).write(bits(value));
                size += 1;
            }
        }

        if unused_size > 0 {
            ks.add(size)
                .write(bits(term(((unused_size as u64 - 1) << 6) | 0x08)));
            heap.hrelease(vs.add(size + unused_size), vs.add(size));
        }
        tuple_arity.write(bits(term((size as u64) << 6)));
        mp.add(1).write(bits(term(size as u64)));
        boxed(mp)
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
        // SAFETY: `hp` is inside the `HAlloc(2 * cells)` block this cursor was created over,
        // and the callers write at most `cells` cells, as the erts loops do.
        unsafe {
            hp.write(bits(head));
            hp.add(1).write(bits(tail));
        }
        self.hp += 2 * std::mem::size_of::<u64>();
        term(hp as u64 | 1)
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
/// Port of erts/emulator/beam/erl_map.h:169 (_HEADER_MAP_SUBTAG_MASK), OTP-29.1.1.
const HEADER_MAP_SUBTAG_MASK: u64 = 0xfc;
/// Port of erts/emulator/beam/erl_map.h:213-216 (HAMT_SUBTAG_*), OTP-29.1.1.
const HAMT_SUBTAG_NODE_BITMAP: u64 = 0x6c;
const HAMT_SUBTAG_HEAD_ARRAY: u64 = 0xac;
const HAMT_SUBTAG_HEAD_BITMAP: u64 = 0xec;
const ITERATOR: Term = Term::atom(atoms::ITERATOR);

/// Slow path of [`hashmap_node_size`] for HAMT heads and collision tuples.
// Port of erts/emulator/beam/erl_map.c:2313-2335 (hashmap_node_size), OTP-29.1.1.
#[cold]
#[inline(never)]
unsafe fn hashmap_node_size_non_bitmap(hdr: u64, nodep: &mut *const u64) -> usize {
    match hdr & HEADER_MAP_SUBTAG_MASK {
        HAMT_SUBTAG_HEAD_ARRAY => {
            // SAFETY: a live HAMT array head stores its size word before its 16 child slots.
            *nodep = unsafe { nodep.add(1) };
            16
        }
        HAMT_SUBTAG_HEAD_BITMAP => {
            // SAFETY: a live HAMT bitmap head stores its size word before its bitmap children.
            *nodep = unsafe { nodep.add(1) };
            Header::from_bits(hdr).hamt_bitmap().count_ones() as usize
        }
        _ => {
            debug_assert_eq!(hdr & 0x3f, 0);
            Header::from_bits(hdr).arityval()
        }
    }
}

/// Number of children in a HAMT head, bitmap node or collision tuple; advances `nodep` past
/// the head's size word.
// Port of erts/emulator/beam/erl_map.c:2313-2335 (hashmap_node_size), OTP-29.1.1.
#[inline(always)]
unsafe fn hashmap_node_size(hdr: u64, nodep: &mut *const u64) -> usize {
    if hdr & HEADER_MAP_SUBTAG_MASK == HAMT_SUBTAG_NODE_BITMAP {
        Header::from_bits(hdr).hamt_bitmap().count_ones() as usize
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
) -> Option<Term> {
    let orig_elems = (*fcalls / ORDERED_ITER_FACTOR).max(1);
    let mut elems = orig_elems;
    let needed = usize::try_from(4 * elems + 2).unwrap();
    let mut hp = heap.alloc_halloc(needed);
    // SAFETY: `HAlloc` reserved `4 * elems + 2` contiguous writable words. Every key lookup
    // reads from the still-live input map and list without collecting.
    unsafe {
        let hp_end = hp.add(needed);
        let mut result = bits(NONE);
        let mut patch_ptr: *mut u64 = &raw mut result;

        while bits(path) & 3 == 1 && elems > 0 {
            let lst = (bits(path) - 1) as *const u64;
            let key = term(*lst);
            let res = hp as u64 + 2;
            let Some(value) = get_ptr(map, key) else {
                *patch_ptr = bits(NONE);
                heap.hrelease(hp_end, hp);
                return None;
            };
            *hp = 3 << 6;
            *hp.add(1) = bits(key);
            *hp.add(2).cast::<Term>() = *value;
            *patch_ptr = res;
            patch_ptr = hp.add(3);
            hp = hp.add(4);
            path = term(*lst.add(1));
            elems -= 1;
        }

        if bits(path) & 3 == 1 {
            *hp = bits(path);
            *hp.add(1) = bits(map);
            let next = hp as u64 + 1;
            hp = hp.add(2);
            debug_assert_eq!(hp, hp_end);
            *patch_ptr = next;
            *fcalls = 0;
            Some(term(result))
        } else if path == Term::NIL {
            heap.hrelease(hp_end, hp);
            *patch_ptr = bits(NONE);
            *fcalls = (*fcalls - ORDERED_ITER_FACTOR * (orig_elems - elems)).max(0);
            Some(term(result))
        } else {
            *patch_ptr = bits(NONE);
            heap.hrelease(hp_end, hp);
            None
        }
    }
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
    // SAFETY: `mp` is a live flatmap; `HAlloc` does not move the source flatmap or key tuple.
    unsafe {
        let mut n = usize::try_from(*mp.add(1)).unwrap();
        let path_bits = bits(path);
        // `!is_small(BIF_ARG_1) || n < unsigned_val(BIF_ARG_1)`
        if path_bits & 0xf != 0xf || path_bits >> 4 > n as u64 {
            return None;
        }
        if n == 0 {
            return Some(if list_mode { acc } else { NONE });
        }
        let ks = (*mp.add(2) - 2) as *const u64;
        let ks = ks.add(1);
        let vs = mp.add(FLATMAP_HEADER_WORDS);
        if list_mode {
            let mut hp = heap.alloc_halloc(5 * n);
            let mut res = bits(acc);
            while n > 0 {
                n -= 1;
                *hp = 2 << 6;
                *hp.add(1) = *ks.add(n);
                *hp.add(2) = *vs.add(n);
                *hp.add(3) = hp as u64 + 2;
                *hp.add(4) = res;
                res = hp.add(3) as u64 + 1;
                hp = hp.add(5);
            }
            Some(term(res))
        } else {
            let mut hp = heap.alloc_halloc(4 * n);
            let mut res = bits(NONE);
            while n > 0 {
                n -= 1;
                *hp = 3 << 6;
                *hp.add(1) = *ks.add(n);
                *hp.add(2) = *vs.add(n);
                *hp.add(3) = res;
                res = hp as u64 + 2;
                hp = hp.add(4);
            }
            Some(term(res))
        }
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
    // SAFETY: `map` is a live HAMT head at `mp`. `HAlloc` never collects, so node and leaf
    // pointers into `map` stay valid across the traversal and output writes stay inside the
    // reserved blocks.
    unsafe {
        let map_size = *mp.add(1);
        let budget = (*fcalls / 4).max(1);
        let mut elems = i32::try_from((budget as u64).min(map_size)).unwrap();

        let mut curr_path: u64;
        let mut path_length: usize = 0;
        let mut path_rest: *const u64 = std::ptr::null();
        let path_bits = bits(path);
        if path_bits & 0xf == 0xf {
            curr_path = path_bits >> 4;
            if curr_path == 0 && elems > MAP_SMALL_MAP_LIMIT {
                elems = MAP_SMALL_MAP_LIMIT;
            }
        } else if path_bits & 3 == 2 {
            let big = (path_bits - 2) as *const u64;
            let hdr = *big;
            if hdr & 0x3f != POS_BIG_SUBTAG {
                return None;
            }
            let arity = Header::from_bits(hdr).arityval();
            path_length = arity - 1;
            curr_path = *big.add(1);
            path_rest = big.add(2);
        } else {
            return None;
        }

        let mut stack_default = WStackDefault::<DEF_WSTACK_SIZE>::new();
        let mut stack = WordStack::declare(&mut stack_default);

        // First look for the starting leaf using `path`, pushing ancestor frames on the way.
        let mut node = bits(map);
        let mut ptr: *const u64;
        let mut sz: usize;
        let mut idx: usize;
        let mut i = 1usize;
        loop {
            ptr = (node - 2) as *const u64;
            let hdr = *ptr;
            ptr = ptr.add(1);
            sz = hashmap_node_size(hdr, &mut ptr);

            let elem = usize::try_from(curr_path & 0xf).unwrap();
            idx = if LIST_MODE {
                sz.wrapping_sub(1).wrapping_sub(elem)
            } else {
                elem
            };
            if idx >= sz {
                return None;
            }

            let child = *ptr.add(idx);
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
                    curr_path = *path_rest;
                    path_length -= 1;
                    path_rest = path_rest.add(1);
                } else {
                    curr_path = 0;
                }
            }
            i += 1;
        }

        let words_per_elem: usize = if LIST_MODE { 5 } else { 4 };
        let needed = words_per_elem * usize::try_from(elems).unwrap();
        let mut hp = heap.alloc_halloc(needed);
        let mut hp_end = hp.add(needed);
        let orig_elems = elems;

        let mut res: u64 = if LIST_MODE { bits(acc) } else { 0 };
        let mut patch_ptr: *mut u64 = &raw mut res;

        // Traverse the HAMT and emit at most `elems` pairs.
        loop {
            if LIST_MODE {
                if usize::try_from(elems).unwrap() < sz
                    && idx == sz - 1
                    && (*((node - 2) as *const u64) & 0x3f == 0)
                {
                    elems = i32::try_from(sz).unwrap();
                    (hp, hp_end) = regrow_collision_block(heap, hp_end, hp, 5 * sz);
                }

                if idx < sz {
                    let limit = i32::try_from(idx + 1).unwrap().min(elems);
                    let mut p = ptr.add(idx);
                    let mut rem = limit;
                    while rem != 0 {
                        let child = *p;
                        if child & 2 != 0 {
                            break;
                        }
                        let lst = (child - 1) as *const u64;
                        let car = *lst;
                        let cdr = *lst.add(1);
                        *hp = 2 << 6;
                        *hp.add(1) = car;
                        *hp.add(2) = cdr;
                        *hp.add(3) = hp as u64 + 2;
                        *hp.add(4) = res;
                        res = hp.add(3) as u64 + 1;
                        hp = hp.add(5);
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
                                stack.push4(
                                    p_node,
                                    p_idx.wrapping_sub(1) as u64,
                                    p_sz as u64,
                                    p_ptr,
                                );
                                break;
                            }
                        }
                    }
                    break;
                } else if idx < sz {
                    stack.push4(node, idx.wrapping_sub(1) as u64, sz as u64, ptr as u64);
                    node = *ptr.add(idx);
                    ptr = (node - 2) as *const u64;
                    let hdr = *ptr;
                    ptr = ptr.add(1);
                    sz = hashmap_node_size(hdr, &mut ptr);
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
                    && (*((node - 2) as *const u64) & 0x3f == 0)
                {
                    elems = i32::try_from(sz).unwrap();
                    (hp, hp_end) = regrow_collision_block(heap, hp_end, hp, 4 * sz);
                }

                if idx < sz {
                    let limit = i32::try_from(sz - idx).unwrap().min(elems);
                    let mut p = ptr.add(idx);
                    let mut rem = limit;
                    while rem != 0 {
                        let child = *p;
                        if child & 2 != 0 {
                            break;
                        }
                        let lst = (child - 1) as *const u64;
                        let car = *lst;
                        let cdr = *lst.add(1);
                        *patch_ptr = hp as u64 + 2;
                        *hp = 3 << 6;
                        *hp.add(1) = car;
                        *hp.add(2) = cdr;
                        patch_ptr = hp.add(3);
                        hp = hp.add(4);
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
                    node = *ptr.add(idx);
                    ptr = (node - 2) as *const u64;
                    let hdr = *ptr;
                    ptr = ptr.add(1);
                    sz = hashmap_node_size(hdr, &mut ptr);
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
                *big_hp = ((big_digits as u64) << 6) | POS_BIG_SUBTAG;
                path_digits = big_hp.add(big_size - 1);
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
                    *path_digits = next_path;
                    path_digits = path_digits.sub(1);
                    next_path = 0;
                }

                next_path <<= PATH_ELEM_SIZE;
                next_path |= path_elem as u64;
            }

            let path_term = if !path_digits.is_null() {
                *path_digits = next_path;
                big_hp as u64 + 2
            } else if next_path <= MAX_SMALL as u64 {
                (next_path << 4) | 0xf
            } else {
                let big = heap.alloc_halloc(2);
                *big = (1 << 6) | POS_BIG_SUBTAG;
                *big.add(1) = next_path;
                big as u64 + 2
            };

            if LIST_MODE {
                let tail_hp = heap.alloc_halloc(4);
                *tail_hp = bits(map);
                *tail_hp.add(1) = res;
                res = tail_hp as u64 + 1;
                *tail_hp.add(2) = path_term;
                *tail_hp.add(3) = res;
                res = tail_hp.add(2) as u64 + 1;
            } else {
                let next_hp = heap.alloc_halloc(2);
                *next_hp = path_term;
                *next_hp.add(1) = bits(map);
                *patch_ptr = next_hp as u64 + 1;
            }
        } else {
            if !LIST_MODE {
                *patch_ptr = bits(NONE);
            }
            heap.hrelease(hp_end, hp);
        }

        *fcalls -= 4 * (orig_elems - elems);
        Some(term(res))
    }
}

/// `erts_internal:map_next/3`. Returns `None` on `BADARG`.
// Port of erts/emulator/beam/erl_map.c:3636-4135 (erts_internal_map_next_3), OTP-29.1.1.
#[inline(always)]
pub fn erts_internal_map_next_3<H: HeapAlloc + ?Sized>(
    heap: &mut H,
    fcalls: &mut i32,
    [path, map, mode]: [Term; 3],
) -> Option<Term> {
    let map_bits = bits(map);
    if map_bits & 3 != 2 {
        return None;
    }
    let mp = (map_bits - 2) as *const u64;
    // SAFETY: `map` is a live boxed term; reading its header word is valid.
    let hdr = unsafe { *mp };
    if hdr & 0x3f != MAP {
        return None;
    }

    let list_mode = if mode == ITERATOR {
        false
    } else if mode == Term::NIL || bits(mode) & 3 == 1 {
        true
    } else {
        return None;
    };

    if !list_mode && (bits(path) & 3 == 1 || path == Term::NIL) {
        return map_next_ordered(heap, fcalls, path, map);
    }

    if hdr & 0xc0 == 0 {
        // SAFETY: `hdr & 0x3f == MAP` and `hdr & 0xc0 == 0` selects a live flatmap.
        unsafe { map_next_flat(heap, path, mp, list_mode, mode) }
    } else if list_mode {
        // SAFETY: `hdr & 0x3f == MAP` and `hdr & 0xc0 != 0` selects a live HAMT head.
        unsafe { map_next_hamt::<true, H>(heap, fcalls, path, map, mp, mode) }
    } else {
        // SAFETY: `hdr & 0x3f == MAP` and `hdr & 0xc0 != 0` selects a live HAMT head.
        unsafe { map_next_hamt::<false, H>(heap, fcalls, path, map, mp, mode) }
    }
}
