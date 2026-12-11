//! Read-only HAMT traversal and the shared term-level bulk constructor.
// Port of erts/emulator/beam/erl_map.c, OTP-29.1.1.
use crate::raw::{hashmap_iterator_init, hashmap_iterator_next};
use crate::stack::WStack;
use crate::{
    Header, HeapAlloc, MAP, MAP_HEADER_TAG_FLATMAP_HEAD, MAP_HEADER_TAG_HAMT_HEAD_ARRAY,
    MAP_HEADER_TAG_HAMT_HEAD_BITMAP, MAP_HEADER_TAG_HAMT_NODE_BITMAP, Term, TermKind,
    internal_hash,
};
use arinsal_alloc::typed::ErtsAlcType;
use smallvec::SmallVec;
use std::mem::MaybeUninit;

/// Number of words in a boxed object whose header is at `ptr`.
///
/// The caller must pass a live, initialized boxed object. Tuple and collision
/// tuple payloads (words 1..) are terms. Record words 1.. are terms. Bignum
/// digits, float payloads, heap-bit length/data, ref payloads, bin-ref
/// ownership, and external identity payloads are raw. A fun has a raw entry
/// pointer in word 1 and term captures from word 2. Sub-bits has its original
/// term in word 4; words 1..3 are raw base/flags and bit offsets. A flatmap
/// has a raw size in word 1, its key-tuple term in word 2, and term values
/// from word 3. HAMT heads have a raw size in word 1 and child terms from word
/// 2; bitmap nodes have child terms from word 1. Leaf cons cells have two term
/// words and no header. Fun entry, external node, and binary owner pointers
/// must be retained separately when the GC copies these raw words.
///
/// # Safety
/// `ptr` must address the live boxed object described by `header`, with its
/// complete payload initialized.
// Port of erts/emulator/beam/erl_gc.h (move_boxed), OTP-29.1.1.
#[inline(always)]
pub unsafe fn boxed_object_words(header: Header, ptr: *const u64) -> usize {
    let mut payload = header.header_arity();
    match header.thing_subtag() {
        MAP => {
            if header.map_kind() == MAP_HEADER_TAG_FLATMAP_HEAD {
                // SAFETY: a live flatmap has its size in word 1.
                payload += unsafe { *ptr.add(1) } as usize + 1;
            } else {
                payload += header.hamt_bitmap().count_ones() as usize;
            }
        }
        crate::FUN => payload += header.fun_num_free(),
        _ => {}
    }
    1 + payload
}

/// Range of tagged term words in a boxed object. All other words are raw.
/// The flatmap key tuple is word 2; HAMT heads and bitmap nodes contain
/// children, while collision tuples use the ordinary tuple layout.
///
/// # Safety
/// `ptr` must address the live, completely initialized boxed object described by `header`.
pub(crate) unsafe fn boxed_term_range(header: Header, ptr: *const u64) -> std::ops::Range<usize> {
    // SAFETY: The caller provides a live, initialized boxed object.
    let words = unsafe { boxed_object_words(header, ptr) };
    match header.thing_subtag() {
        crate::ARITY | crate::RECORD => 1..words,
        MAP => child_range(header, words),
        crate::FUN => 2..words,
        crate::SUB_BITS => 4..5,
        crate::POS_BIG
        | crate::NEG_BIG
        | crate::REF
        | crate::FLOAT
        | crate::HEAP_BITS
        | crate::BIN_REF
        | crate::EXTERNAL_PID
        | crate::EXTERNAL_PORT
        | crate::EXTERNAL_REF => 0..0,
        other => panic!("invalid boxed subtag {other:#x}"),
    }
}

/// Size stored in the head of a map.
pub(crate) fn len(map: Term) -> usize {
    // SAFETY: map heads have a raw size in word 1.
    unsafe { *map.raw_ptr().add(1) as usize }
}

/// Term-bearing child slots in a map node (excluding the flatmap key tuple).
// Port of erts/emulator/beam/erl_map.h (is_hashmap_header_node), OTP-29.1.1.
pub(crate) fn child_range(header: Header, words: usize) -> std::ops::Range<usize> {
    if header.map_kind() == MAP_HEADER_TAG_HAMT_NODE_BITMAP {
        1..words
    } else {
        2..words
    }
}

/// Iterate map entries without materializing a pair array.
pub(crate) struct PairIter {
    map: Term,
    flat_index: usize,
    nodes: WStack<u64, 16>,
}

impl PairIter {
    // Port of erts/emulator/beam/erl_map.c:2320-2410, OTP-29.1.1.
    pub(crate) fn new(map: Term) -> Self {
        let mut result = Self {
            map,
            flat_index: 0,
            nodes: WStack::new(),
        };
        if map.is_hashmap() {
            hashmap_iterator_init(&mut result.nodes, map);
        }
        result
    }
}

// Port of the direct flatmap key/value arrays used by erts_cmp_compound
// (erts/emulator/beam/utils.c:2030-2104), OTP-29.1.1.
pub(crate) fn with_flatmap_arrays<R>(
    map: Term,
    body: impl for<'a> FnOnce(&'a [u64], &'a [u64]) -> R,
) -> Option<R> {
    // SAFETY: callers retain the source map and its owning heap for the callback.
    let view = unsafe { map.flatmap_ref()? };
    Some(view.with_arrays(body))
}

impl Iterator for PairIter {
    type Item = (Term, Term);
    // Port of erts/emulator/beam/erl_map.c:2337-2376 (hashmap_iterator_next), OTP-29.1.1.
    fn next(&mut self) -> Option<Self::Item> {
        if !self.map.is_hashmap() {
            let index = self.flat_index;
            let pair = with_flatmap_arrays(self.map, |keys, values| {
                (index < keys.len()).then(|| (Term(keys[index]), Term(values[index])))
            })?;
            let pair = pair?;
            self.flat_index += 1;
            return Some(pair);
        }
        if self.nodes.is_empty() {
            return None;
        }
        crate::hashmap_leaf_pair(hashmap_iterator_next(&mut self.nodes))
    }
}

/// Iterate a hashmap's key/value pairs in OTP iterator order without collecting them.
///
/// Port of `hashmap_iterator_init` and `hashmap_iterator_next` in
/// erts/emulator/beam/erl_map.c:2320-2410, OTP-29.1.1.
pub fn hashmap_pairs(map: Term) -> Option<impl Iterator<Item = (Term, Term)>> {
    (map.classify() == TermKind::Map && map.is_hashmap()).then(|| PairIter::new(map))
}

/// Collect pairs in `maps:to_list/1` order.
pub(crate) fn pairs(map: Term) -> Vec<(Term, Term)> {
    if !map.is_hashmap() {
        // SAFETY: the caller keeps the source heap live during traversal.
        return unsafe { map.flatmap_ref().unwrap() }.iter().collect();
    }
    // Child HAMT nodes are map terms too, but only the head stores the map's
    // entry count in word 1. Grow from the iterator so internal nodes do not
    // interpret their first child term as a capacity.
    let mut result = Vec::new();
    result.extend(PairIter::new(map));
    result
}

/// Return the direct child terms of an OTP-layout hashmap node in storage order.
///
/// Flatmaps have no HAMT children and return `None`.
pub fn hashmap_node_children(node: Term) -> Option<Vec<Term>> {
    let is_map_node = node.is_hashmap();
    let is_collision = node
        .header()
        .is_some_and(|header| header & 63 == crate::ARITY);
    if !is_map_node && !is_collision {
        return None;
    }
    Some(
        crate::MapNodeChildren::new(node)
            .expect("validated HAMT node or collision tuple")
            .rev()
            .collect(),
    )
}

/// Return the stored flatmap keys in their tuple order.
pub fn flatmap_keys(map: Term) -> Option<Vec<Term>> {
    if map.is_hashmap() || map.classify() != TermKind::Map {
        return None;
    }
    Some(PairIter::new(map).map(|(key, _)| key).collect())
}

// Port of erts/emulator/beam/erl_map.h:178-220 (HAMT headers, HAMT_MAX_LEVEL), OTP-29.1.1.
pub(crate) const HAMT_MAX_LEVEL: usize = 16;
pub(crate) const fn node_bitmap_header(bitmap: u64) -> Header {
    Header::make_map_header(MAP_HEADER_TAG_HAMT_NODE_BITMAP, 0, bitmap as u16)
}
pub(crate) const fn head_bitmap_header(bitmap: u64) -> Header {
    Header::make_map_header(MAP_HEADER_TAG_HAMT_HEAD_BITMAP, 1, bitmap as u16)
}
pub(crate) const HEAD_ARRAY_HEADER: Header =
    Header::make_map_header(MAP_HEADER_TAG_HAMT_HEAD_ARRAY, 1, u16::MAX);

/// Temporary hash/leaf record of the bulk HAMT constructors.
///
/// Port of erts/emulator/beam/erl_map.c:80 (hxnode_t), OTP-29.1.1.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct HxNode {
    /// Swizzled hash (path slots from the most significant nibble).
    pub hx: u64,
    /// Number of array entries this node stands for (collision runs).
    pub skip: usize,
    /// Input position; the highest position wins among duplicate keys.
    pub i: usize,
    /// Leaf cons `[Key | Value]`, or a collision node after chunking.
    pub val: Term,
}
impl HxNode {
    /// Record for the leaf `val` (a `[Key | Value]` cons) at input position `i`.
    #[inline(always)]
    pub fn new(key: Term, val: Term, i: usize) -> Self {
        Self {
            hx: swizzle_map_hash(internal_hash(key)),
            skip: 1,
            i,
            val,
        }
    }
}

/// Reverse the 4-bit path slots of `hash` so that sorting orders by HAMT path.
///
/// Port of erts/emulator/beam/erl_map.c:4170 (swizzle_map_hash), OTP-29.1.1.
#[inline(always)]
pub fn swizzle_map_hash(hash: u64) -> u64 {
    const MASK: u64 = 0xF0F0_F0F0_F0F0_F0F0;
    let result = hash.swap_bytes();
    ((result & MASK) >> 4) | ((result & (MASK >> 4)) << 4)
}

// Port of erts/emulator/beam/erl_map.c:108-109 (cdepth, maskval), OTP-29.1.1.
pub(crate) fn cdepth(v1: u64, v2: u64) -> usize {
    ((v1 ^ v2).leading_zeros() >> 2) as usize
}
pub(crate) fn maskval(v: u64, level: usize) -> u64 {
    (v >> (((HAMT_MAX_LEVEL - 1) - level) * 4)) & 0xF
}

/// Fresh heap words (`erts_produce_heap` / `HAlloc`).
///
/// `T` is `MaybeUninit<u64>` or [`Term`] (`repr(transparent)` over one word).
fn alloc_words<'a, T, H: HeapAlloc + ?Sized>(
    heap: &mut H,
    words: usize,
    extra: usize,
) -> (&'a mut [T], *mut u64) {
    let ptr = heap.alloc_halloc_with_extra(words, extra);
    const {
        assert!(std::mem::size_of::<T>() == 8);
        assert!(std::mem::align_of::<T>() == 8);
    }
    // SAFETY: `HeapAlloc::alloc` returned `words` exclusive, aligned machine words
    // (HAlloc, erl_map.c:376). This is the one slice view of that block. A `Term`
    // slot is an Eterm: the caller stores it before loading it (erl_map.c:399-455).
    let slice = unsafe { std::slice::from_raw_parts_mut(ptr.cast::<T>(), words) };
    (slice, ptr)
}

/// Fresh, uninitialized heap words (`erts_produce_heap`).
fn produce<'a, H: HeapAlloc + ?Sized>(
    heap: &mut H,
    words: usize,
    extra: usize,
) -> (&'a mut [MaybeUninit<u64>], *mut u64) {
    alloc_words(heap, words, extra)
}

/// `HAlloc` `words` machine words and view them as `Eterm` slots.
///
/// Port of `Eterm *hp = HAlloc(p, words)` in erts/emulator/beam/erl_map.c:376,
/// OTP-29.1.1. The slice is that block. Each slot is stored before it is loaded,
/// as `flatmap_from_validated_list` does at erl_map.c:399-455.
pub fn alloc_terms<'a, H: HeapAlloc + ?Sized>(
    heap: &mut H,
    words: usize,
) -> (&'a mut [Term], *mut u64) {
    alloc_words(heap, words, 0)
}

/// Allocate one node holding exactly `words`.
fn produce_words<H: HeapAlloc + ?Sized>(heap: &mut H, words: &[u64], extra: usize) -> Term {
    let (slice, ptr) = produce(heap, words.len(), extra);
    for (slot, word) in slice.iter_mut().zip(words) {
        slot.write(*word);
    }
    Term::from_ptr(ptr, 2)
}

/// Swizzled hash of a map key, as stored in [`HxNode::hx`].
///
/// Port of erts/emulator/beam/erl_map.c:731-732 (hashmap_make_hash, swizzle_map_hash),
/// OTP-29.1.1.
#[inline(always)]
pub fn hashmap_key_hash(key: Term) -> u64 {
    swizzle_map_hash(internal_hash(key))
}

/// Allocate the `[Key | Value]` leaf conses of `ks`/`vs` in one block and
/// return their hash records, as the callers of `hashmap_from_unsorted_array` do.
///
/// Port of erts/emulator/beam/erl_map.c:720-747 (leaf setup of
/// erts_hashmap_from_ks_and_vs_extra), OTP-29.1.1.
pub fn hashmap_leaves<H: HeapAlloc + ?Sized>(
    pairs: impl ExactSizeIterator<Item = (Term, Term)>,
    heap: &mut H,
) -> crate::raw::HxNodeArray {
    let n = pairs.len();
    let (slice, ptr) = produce(heap, 2 * n, 0);
    let mut hxns = crate::raw::HxNodeArray::new(n, ErtsAlcType::TMP);
    for (i, (key, value)) in pairs.enumerate() {
        let hx = hashmap_key_hash(key);
        slice[2 * i].write(key.bits());
        slice[2 * i + 1].write(value.bits());
        hxns.push(HxNode {
            hx,
            skip: 1,
            i,
            val: Term::from_ptr(ptr.wrapping_add(2 * i), 1),
        });
    }
    hxns
}

/// [`hashmap_leaves`] for entries whose swizzled hash is already known (the yielding
/// constructors hash while they walk the input list).
///
/// Port of erts/emulator/beam/erl_map.c:506-531 (leaf setup of hashmap_from_validated_list),
/// OTP-29.1.1.
pub fn hashmap_leaves_hashed<H: HeapAlloc + ?Sized>(
    entries: &[(u64, Term, Term)],
    heap: &mut H,
) -> crate::raw::HxNodeArray {
    let n = entries.len();
    let (slice, ptr) = produce(heap, 2 * n, 0);
    let mut hxns = crate::raw::HxNodeArray::new(n, ErtsAlcType::MAP_TRAP);
    for (i, &(hx, key, value)) in entries.iter().enumerate() {
        slice[2 * i].write(key.bits());
        slice[2 * i + 1].write(value.bits());
        hxns.push(HxNode {
            hx,
            skip: 1,
            i,
            val: Term::from_ptr(ptr.wrapping_add(2 * i), 1),
        });
    }
    hxns
}

pub(crate) fn leaf_key(leaf: Term) -> Term {
    // SAFETY: hash records hold live leaf conses until chunking replaces them.
    unsafe { leaf.cons_ref() }.expect("HAMT leaf").0
}

/// Build a HAMT from unsorted leaf records. Returns `None` when
/// `reject_dupkeys` is set and two leaves have equal keys; otherwise the leaf
/// with the highest input position wins.
///
/// Port of erts/emulator/beam/erl_map.c:774-855 (hashmap_from_unsorted_array), OTP-29.1.1.
pub fn hashmap_from_unsorted_array<H: HeapAlloc + ?Sized>(
    hxns: &mut [HxNode],
    reject_dupkeys: bool,
    heap: &mut H,
) -> Option<Term> {
    let mut random = || crate::erts_sched_local_random_no_scheduler(0);
    hashmap_from_unsorted_array_with_random(hxns, reject_dupkeys, heap, &mut random)
}

/// [`hashmap_from_unsorted_array`] with the scheduler random source of the calling erts path.
pub fn hashmap_from_unsorted_array_with_random<H: HeapAlloc + ?Sized>(
    hxns: &mut [HxNode],
    reject_dupkeys: bool,
    heap: &mut H,
    random: &mut impl FnMut() -> u32,
) -> Option<Term> {
    let n = hxns.len();
    assert!(n > 0);
    crate::hamt_yield::qsort_nodes(hxns, false, random);
    let mut ix = 0;
    let mut cx = 0;
    while ix < n - 1 {
        if hxns[ix].hx == hxns[ix + 1].hx {
            let mut jx = ix + 2;
            while jx < n && hxns[ix].hx == hxns[jx].hx {
                jx += 1;
            }
            crate::hamt_yield::qsort_nodes(&mut hxns[ix..jx], true, random);
            while ix < jx {
                let mut lx = ix;
                loop {
                    ix += 1;
                    if !(ix < jx && crate::exact_eq(leaf_key(hxns[ix].val), leaf_key(hxns[lx].val)))
                    {
                        break;
                    }
                    if reject_dupkeys {
                        return None;
                    }
                    if hxns[ix].i > hxns[lx].i {
                        lx = ix;
                    }
                }
                hxns[cx].hx = hxns[lx].hx;
                hxns[cx].val = hxns[lx].val;
                cx += 1;
            }
            ix = jx;
            continue;
        }
        if ix > cx {
            hxns[cx].hx = hxns[ix].hx;
            hxns[cx].val = hxns[ix].val;
        }
        cx += 1;
        ix += 1;
    }
    if ix < n {
        hxns[cx].hx = hxns[ix].hx;
        hxns[cx].val = hxns[ix].val;
        cx += 1;
    }
    if cx > 1 {
        return Some(hashmap_from_sorted_unique_array(&mut hxns[..cx], heap));
    }
    // One item: the swizzled hash keeps the root slot in its top nibble.
    let slot = hxns[0].hx >> ((HAMT_MAX_LEVEL - 1) * 4);
    Some(produce_words(
        heap,
        &[head_bitmap_header(1 << slot).bits(), 1, hxns[0].val.bits()],
        0,
    ))
}

// Port of erts/emulator/beam/erl_map.c:112 (HALLOC_EXTRA), OTP-29.1.1.
const HALLOC_EXTRA: usize = 200;

// Port of erts/emulator/beam/erl_map.c:857-911 (hashmap_from_sorted_unique_array), OTP-29.1.1.
fn hashmap_from_sorted_unique_array<H: HeapAlloc + ?Sized>(
    hxns: &mut [HxNode],
    heap: &mut H,
) -> Term {
    let n = hxns.len();
    let mut ix = 0;
    let mut elems = 1;
    while ix < n - 1 {
        if hxns[ix].hx == hxns[ix + 1].hx {
            let mut jx = ix + 2;
            while jx < n && hxns[ix].hx == hxns[jx].hx {
                jx += 1;
            }
            let n_colliders = jx - ix;
            let (words, ptr) = produce(heap, 1 + n_colliders, HALLOC_EXTRA);
            words[0].write((n_colliders as u64) << 6);
            for (word, node) in words[1..].iter_mut().zip(&hxns[ix..jx]) {
                word.write(node.val.bits());
            }
            hxns[ix].val = Term::from_ptr(ptr, 2);
            hxns[ix].skip = n_colliders;
            ix = jx;
            if ix < n {
                elems += 1;
            }
            continue;
        }
        hxns[ix].skip = 1;
        elems += 1;
        ix += 1;
    }
    hashmap_from_chunked_array(hxns, elems, n, heap)
}

/// Wrap `res` in single-child bitmap nodes from level `HAMT_MAX_LEVEL - 1` down to `stop + 1`.
fn collision_chain<H: HeapAlloc + ?Sized>(
    mut res: Term,
    v: u64,
    stop: usize,
    heap: &mut H,
) -> Term {
    let mut dc = HAMT_MAX_LEVEL - 1;
    while dc > stop {
        res = produce_words(
            heap,
            &[node_bitmap_header(1 << maskval(v, dc)).bits(), res.bits()],
            HALLOC_EXTRA,
        );
        dc -= 1;
    }
    res
}

/// Pop `sz - 1` siblings from `stack` behind `res` into a node with `header`.
// Port of erts/emulator/beam/erl_map.c:919-1158 (hashmap_from_chunked_array), OTP-29.1.1.
fn stack_node<H: HeapAlloc + ?Sized>(
    header: &[u64],
    res: Term,
    sz: usize,
    stack: &mut SmallVec<[u64; 16]>,
    heap: &mut H,
) -> Term {
    let word_count = header.len() + sz;
    let extra = if header.len() == 1 { HALLOC_EXTRA } else { 0 };
    let (words, ptr) = produce(heap, word_count, extra);
    for (word, value) in words.iter_mut().zip(header) {
        word.write(*value);
    }
    words[header.len()].write(res.bits());
    for word in &mut words[header.len() + 1..] {
        word.write(stack.pop().expect("HAMT build stack"));
    }
    Term::from_ptr(ptr, 2)
}

// Port of erts/emulator/beam/erl_map.c:919-1158 (hashmap_from_chunked_array), OTP-29.1.1.
fn hashmap_from_chunked_array<H: HeapAlloc + ?Sized>(
    hxns: &[HxNode],
    n: usize,
    size: usize,
    heap: &mut H,
) -> Term {
    let mut stack: SmallVec<[u64; 16]> = SmallVec::new();
    if n == 1 {
        // Every key shares all HAMT_MAX_LEVEL hash slots.
        let v = hxns[0].hx;
        let res = collision_chain(hxns[0].val, v, 0, heap);
        let slot = maskval(v, 0);
        return produce_words(
            heap,
            &[
                head_bitmap_header(1 << slot).bits(),
                size as u64,
                res.bits(),
            ],
            0,
        );
    }

    let mut ix = 0;
    let mut d = 0;
    let mut vp = hxns[ix].hx;
    let mut v = hxns[ix + hxns[ix].skip].hx;
    debug_assert!(vp > v);
    let mut slot = maskval(vp, d);
    while slot == maskval(v, d) {
        stack.push(1 << slot);
        d += 1;
        slot = maskval(vp, d);
    }
    let mut res = hxns[ix].val;
    if hxns[ix].skip > 1 {
        res = collision_chain(res, vp, d, heap);
    }
    stack.push(res.bits());
    stack.push(1 << slot);

    for _ in 0..n - 2 {
        let mut hdr = stack.pop().expect("HAMT build stack");
        ix += hxns[ix].skip;
        let vn = hxns[ix + hxns[ix].skip].hx;
        let dn = cdepth(v, vn);
        debug_assert!(v > vn);
        res = hxns[ix].val;
        if hxns[ix].skip > 1 {
            res = collision_chain(res, v, d.max(dn), heap);
        }
        if d < dn {
            while d < dn {
                stack.push(hdr | 1 << maskval(v, d));
                d += 1;
                hdr = 0;
            }
            stack.push(res.bits());
            stack.push(1 << maskval(v, d));
        } else if d == dn {
            stack.push(res.bits());
            stack.push(hdr | 1 << maskval(v, d));
        } else {
            while dn != d {
                hdr |= 1 << maskval(v, d);
                let sz = (hdr as u16).count_ones() as usize;
                res = stack_node(&[node_bitmap_header(hdr).bits()], res, sz, &mut stack, heap);
                hdr = stack.pop().expect("HAMT build stack");
                d -= 1;
            }
            stack.push(res.bits());
            stack.push(hdr);
        }
        vp = v;
        v = vn;
        d = dn;
    }

    let mut dn = cdepth(vp, v);
    ix += hxns[ix].skip;
    res = hxns[ix].val;
    if hxns[ix].skip > 1 {
        res = collision_chain(res, v, dn, heap);
    }
    let mut hdr = stack.pop().expect("HAMT build stack");
    while dn > 0 {
        hdr |= 1 << maskval(v, dn);
        let sz = (hdr as u16).count_ones() as usize;
        res = stack_node(&[node_bitmap_header(hdr).bits()], res, sz, &mut stack, heap);
        hdr = stack.pop().expect("HAMT build stack");
        dn -= 1;
    }
    hdr |= 1 << maskval(v, dn);
    let sz = (hdr as u16).count_ones() as usize;
    let header = if hdr == 0xffff {
        HEAD_ARRAY_HEADER
    } else {
        head_bitmap_header(hdr)
    };
    let root = stack_node(&[header.bits(), size as u64], res, sz, &mut stack, heap);
    debug_assert!(stack.is_empty());
    root
}

/// Build a HAMT from parallel key and value arrays (more than `MAP_SMALL_MAP_LIMIT`
/// entries), plus an optional extra pair. Returns `None` if `reject_dupkeys` is set
/// and a key repeats; otherwise later entries win.
///
/// Port of erts/emulator/beam/erl_map.c:712-759 (erts_hashmap_from_ks_and_vs_extra), OTP-29.1.1.
pub fn hashmap_from_ks_and_vs_extra<H: HeapAlloc + ?Sized>(
    ks: &[Term],
    vs: &[Term],
    extra: Option<(Term, Term)>,
    reject_dupkeys: bool,
    heap: &mut H,
) -> Option<Term> {
    let mut random = || crate::erts_sched_local_random_no_scheduler(0);
    hashmap_from_ks_and_vs_extra_with_random(ks, vs, extra, reject_dupkeys, heap, &mut random)
}

/// [`hashmap_from_ks_and_vs_extra`] with the scheduler random source of the calling erts path.
pub fn hashmap_from_ks_and_vs_extra_with_random<H: HeapAlloc + ?Sized>(
    ks: &[Term],
    vs: &[Term],
    extra: Option<(Term, Term)>,
    reject_dupkeys: bool,
    heap: &mut H,
    random: &mut impl FnMut() -> u32,
) -> Option<Term> {
    debug_assert_eq!(ks.len(), vs.len());
    let pairs = ks.iter().copied().zip(vs.iter().copied()).chain(extra);
    let mut hxns = hashmap_leaves(
        ExactPairs(pairs, ks.len() + usize::from(extra.is_some())),
        heap,
    );
    hashmap_from_unsorted_array_with_random(&mut hxns, reject_dupkeys, heap, random)
}

/// `erts_hashmap_from_ks_and_vs`: later duplicates win.
///
/// Port of erts/emulator/beam/erl_map.h:122, OTP-29.1.1.
pub fn hashmap_from_ks_and_vs<H: HeapAlloc + ?Sized>(
    ks: &[Term],
    vs: &[Term],
    heap: &mut H,
) -> Term {
    hashmap_from_ks_and_vs_extra(ks, vs, None, false, heap).expect("duplicates accepted")
}

/// [`hashmap_from_ks_and_vs`] with the scheduler random source of the calling erts path.
pub fn hashmap_from_ks_and_vs_with_random<H: HeapAlloc + ?Sized>(
    ks: &[Term],
    vs: &[Term],
    heap: &mut H,
    random: &mut impl FnMut() -> u32,
) -> Term {
    hashmap_from_ks_and_vs_extra_with_random(ks, vs, None, false, heap, random)
        .expect("duplicates accepted")
}

struct ExactPairs<I>(I, usize);
impl<I: Iterator<Item = (Term, Term)>> Iterator for ExactPairs<I> {
    type Item = (Term, Term);
    fn next(&mut self) -> Option<Self::Item> {
        let item = self.0.next()?;
        self.1 -= 1;
        Some(item)
    }
    fn size_hint(&self) -> (usize, Option<usize>) {
        (self.1, Some(self.1))
    }
}
impl<I: Iterator<Item = (Term, Term)>> ExactSizeIterator for ExactPairs<I> {}

/// Construct an OTP-layout HAMT from distinct pairs; callers handle duplicate keys.
/// This is the shared bulk-construction entry point for `arinsal_maps`.
pub fn build_hamt_from_unique<H: HeapAlloc + ?Sized>(
    entries: &[(Term, Term)],
    heap: &mut H,
) -> Term {
    let mut random = || crate::erts_sched_local_random_no_scheduler(0);
    build_hamt_from_unique_with_random(entries, heap, &mut random)
}

/// [`build_hamt_from_unique`] with the scheduler random source of the calling erts path.
pub fn build_hamt_from_unique_with_random<H: HeapAlloc + ?Sized>(
    entries: &[(Term, Term)],
    heap: &mut H,
    random: &mut impl FnMut() -> u32,
) -> Term {
    let mut hxns = hashmap_leaves(entries.iter().copied(), heap);
    hashmap_from_unsorted_array_with_random(&mut hxns, false, heap, random)
        .expect("duplicates accepted")
}
