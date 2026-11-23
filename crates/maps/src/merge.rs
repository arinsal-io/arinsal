//! `maps:merge/2`, `maps:from_list/1` and `maps:from_keys/2` as erts builds
//! them: single-pass flatmap merge, structural HAMT merge with node reuse and
//! reduction-bounded yielding, and hash-sorted bulk HAMT construction.

use super::{
    LIMIT, MAP, MAP_HEADER_FLATMAP, MapError, MapResult, bits, boxed, exact_cmp, key_cmp, term,
};
use crate::raw::{HamtChildren, HamtCursor};
use arinsal_term::{HeapAlloc, Term, TermBuilder, TermError, WStack, exact_eq};
use smallvec::SmallVec;
use std::cmp::Ordering;
use std::mem::MaybeUninit;

// Port of erts/emulator/beam/erl_map.h:220 (HAMT_MAX_LEVEL), OTP-29.1.1.
const HAMT_MAX_LEVEL: usize = 16;
const HEAD_ARRAY: u64 = 2;
const HEAD_BITMAP: u64 = 3;
const NODE_BITMAP: u64 = 1;
// Port of erts/emulator/beam/erl_map.c:112 (HALLOC_EXTRA), OTP-29.1.1.
const HALLOC_EXTRA: usize = 200;

// Port of erts_write_heap_filler (erl_term.h:1500), OTP-29.1.1.
fn heap_filler_header(words: usize) -> u64 {
    debug_assert!(words > 0);
    ((words as u64 - 1) << 6) | 0x08
}

/// Fresh, uninitialized heap words (`HAlloc`).
#[inline(always)]
pub(crate) fn produce<'a, H: HeapAlloc + ?Sized>(
    heap: &mut H,
    words: usize,
) -> Result<(&'a mut [MaybeUninit<u64>], *mut u64), TermError> {
    let ptr = heap.alloc(words).ok_or(TermError::HeapFull)?;
    Ok((uninitialized_words(ptr, words), ptr))
}

/// Fresh words allocated with ERTS's merge-node fragment reserve.
fn produce_with_extra<'a, H: HeapAlloc + ?Sized>(
    heap: &mut H,
    words: usize,
    extra: usize,
) -> Result<(&'a mut [MaybeUninit<u64>], *mut u64), TermError> {
    let ptr = heap
        .alloc_with_extra(words, extra)
        .ok_or(TermError::HeapFull)?;
    Ok((uninitialized_words(ptr, words), ptr))
}

fn uninitialized_words<'a>(ptr: *mut u64, words: usize) -> &'a mut [MaybeUninit<u64>] {
    // SAFETY: the allocator returned `words` writable words that nothing else
    // references; MaybeUninit admits their uninitialized contents.
    unsafe { std::slice::from_raw_parts_mut(ptr.cast::<MaybeUninit<u64>>(), words) }
}

/// The words of a live boxed object: header plus `len - 1` payload words.
pub(crate) fn boxed_words<'a>(object: Term, len: usize) -> &'a [u64] {
    // SAFETY: callers pass a live boxed object of at least `len` words; heap
    // objects are not moved or freed while a BIF reads them.
    unsafe { std::slice::from_raw_parts(object.raw_ptr(), len) }
}

/// Key and value of a HAMT leaf cons.
pub(crate) fn leaf(cons: Term) -> (Term, Term) {
    // SAFETY: HAMT leaves are live conses.
    unsafe { cons.cons_ref() }.expect("HAMT leaf")
}

fn is_leaf(node: Term) -> bool {
    bits(node) & 3 == 1
}

/// A HAMT node: its header and its words (children start after the head size).
pub(crate) enum NodeView<'a> {
    /// Bitmap or array node: child terms in slot order.
    Bitmap(&'a [u64]),
    /// Collision tuple of leaves in `CMP_TERM` order.
    Collision(&'a [u64]),
}

/// Decode a HAMT head, bitmap node or collision tuple.
///
/// Port of erts/emulator/beam/erl_map.h:178-205 (HAMT headers), OTP-29.1.1.
pub(crate) fn node_view<'a>(node: Term) -> NodeView<'a> {
    let header = node.header().expect("HAMT node");
    if header & 63 == MAP {
        let bitmap = ((header >> 16) & 0xffff) as u32;
        let (skip, count) = match (header >> 6) & 3 {
            HEAD_ARRAY => (2, 16),
            HEAD_BITMAP => (2, bitmap.count_ones() as usize),
            NODE_BITMAP => (1, bitmap.count_ones() as usize),
            _ => unreachable!("flatmap is not a HAMT node"),
        };
        NodeView::Bitmap(&boxed_words(node, skip + count)[skip..])
    } else {
        let arity = (header >> 6) as usize;
        NodeView::Collision(&boxed_words(node, 1 + arity)[1..])
    }
}

/// Size word of a HAMT head.
fn hashmap_size(map: Term) -> usize {
    boxed_words(map, 2)[1] as usize
}

/// Flatmap keys and values.
pub(crate) fn flatmap_kv<'a>(map: Term) -> (&'a [u64], &'a [u64], Term) {
    let n = boxed_words(map, 2)[1] as usize;
    flatmap_kv_with_size(map, n)
}

/// Flatmap key and value words when the caller already has its checked size.
#[inline(always)]
pub(crate) fn flatmap_kv_with_size<'a>(map: Term, n: usize) -> (&'a [u64], &'a [u64], Term) {
    let words = boxed_words(map, 3 + n);
    let keys = term(words[2]);
    (&boxed_words(keys, 1 + n)[1..], &words[3..], keys)
}

// Port of erts/emulator/beam/erl_map.c:1858-1865 (hashmap_subtree_size), OTP-29.1.1.
fn hashmap_subtree_size(node: Term) -> usize {
    let mut stack: SmallVec<[(Term, usize); 8]> = SmallVec::new();
    stack.push((node, 0));
    let mut size = 0;
    while let Some((parent, index)) = stack.last().copied() {
        let children = match node_view(parent) {
            NodeView::Bitmap(children) | NodeView::Collision(children) => children,
        };
        if index == children.len() {
            stack.pop();
            continue;
        }
        stack.last_mut().expect("subtree stack").1 += 1;
        let child = term(children[index]);
        if is_leaf(child) {
            size += 1;
        } else {
            stack.push((child, 0));
        }
    }
    size
}

/// Map a fallible heap construction to the public map error type. Runtime BIFs
/// use `ProcessHeapHandle`, so heap exhaustion is only possible for callers that
/// deliberately supply a finite standalone heap.
pub(crate) fn allocation_result<T>(result: Result<T, TermError>) -> MapResult<T> {
    result.map_err(|_| MapError::Allocation)
}

/// Build a flatmap from key/value arrays already in flatmap key order.
pub(crate) fn flatmap_from_sorted<H: HeapAlloc + ?Sized>(
    ks: &[Term],
    vs: &[Term],
    heap: &mut H,
) -> Result<Term, TermError> {
    // Port of erts/emulator/beam/erl_map.c:379-457 (heap layout), OTP-29.1.1.
    let n = ks.len();
    if n == 0 {
        return super::empty_flatmap(heap);
    }
    let (slice, ptr) = produce(heap, 4 + 2 * n)?;
    slice[0].write((n as u64) << 6);
    for (slot, key) in slice[1..=n].iter_mut().zip(ks) {
        slot.write(bits(*key));
    }
    slice[1 + n].write(MAP_HEADER_FLATMAP);
    slice[2 + n].write(n as u64);
    slice[3 + n].write(ptr as u64 | 2);
    for (slot, value) in slice[4 + n..].iter_mut().zip(vs) {
        slot.write(bits(*value));
    }
    Ok(term(ptr.wrapping_add(1 + n) as u64 | 2))
}

/// Build the flatmap produced when deleting a HAMT key shrinks it to flatmap size.
///
/// Port of `hashmap_delete`'s small-map branch and `erts_validate_and_sort_flatmap`
/// in erts/emulator/beam/erl_map.c:2980-3038 and :3187-3212, OTP-29.1.1. The
/// final map block is filled directly from the iterator, then sorted in place.
pub(crate) fn flatmap_from_hashmap_without<H: HeapAlloc + ?Sized>(
    map: Term,
    removed_key: Term,
    size: usize,
    heap: &mut H,
) -> Result<Term, TermError> {
    if size == 0 {
        return super::empty_flatmap(heap);
    }
    let words = 4 + 2 * size;
    let (block, ptr) = arinsal_term::alloc_terms(heap, words)?;
    block[0] = term((size as u64) << 6);
    let map_at = size + 1;
    let values_at = map_at + 3;
    block[map_at] = term(MAP_HEADER_FLATMAP);
    block[map_at + 1] = term(size as u64);
    block[map_at + 2] = term(ptr as u64 | 2);

    let mut written = 0;
    for (key, value) in arinsal_term::hashmap_pairs(map).expect("checked hashmap") {
        if exact_eq(key, removed_key) {
            continue;
        }
        block[1 + written] = key;
        block[values_at + written] = value;
        written += 1;
    }
    assert_eq!(written, size, "deletion size matches hashmap iterator");

    // erts_validate_and_sort_flatmap uses the same insertion sort over parallel arrays.
    for ix in 1..size {
        let mut jx = ix;
        while jx > 0 && super::flatmap_key_cmp(block[1 + jx], block[jx]) == Ordering::Less {
            block.swap(1 + jx, jx);
            block.swap(values_at + jx, values_at + jx - 1);
            jx -= 1;
        }
    }
    Ok(term(ptr.wrapping_add(map_at) as u64 | 2))
}

/// Hash-sorted HAMT from unique (or later-wins) key/value arrays.
fn hashmap_from_pairs<H: HeapAlloc + ?Sized>(
    pairs: impl ExactSizeIterator<Item = (Term, Term)>,
    heap: &mut H,
) -> Result<Term, TermError> {
    // Port of the leaf/hxnode loops in `erts_hashmap_from_ks_and_vs_extra`,
    // `flatmap_merge`, and `map_merge_mixed`, erl_map.c:716-755 and :1387-1465,
    // OTP-29.1.1.
    // erts hashes each pair while it fills the heap leaf and hxnode array;
    // do not stage a second Vec of `(hash, key, value)` tuples first.
    let size = pairs.len();
    let mut leaves = TermBuilder::new(heap).reserve_cons_list(size)?;
    let mut hxns = Vec::with_capacity(size);
    leaves.fill_cons_cells_with(size, pairs, |index, key, _, leaf| {
        hxns.push(arinsal_term::HxNode::new(key, leaf, index));
    })?;
    leaves.finish_cells()?;
    let mut random = || arinsal_sched::erts_sched_local_random(0);
    Ok(
        arinsal_term::hashmap_from_unsorted_array_with_random(&mut hxns, false, heap, &mut random)?
            .expect("duplicates accepted"),
    )
}

// Port of erts/emulator/beam/erl_map.c:1286-1423 (flatmap_merge), OTP-29.1.1.
pub fn flatmap_merge<H: HeapAlloc + ?Sized>(
    map1: Term,
    map2: Term,
    heap: &mut H,
) -> Result<Term, TermError> {
    let (ks1, vs1, keys1) = flatmap_kv(map1);
    let (ks2, vs2, keys2) = flatmap_kv(map2);
    let (n1, n2) = (ks1.len(), ks2.len());
    if n1 == 0 {
        return Ok(map2);
    }
    if n2 == 0 {
        return Ok(map1);
    }
    let capacity = n1 + n2;
    let words_needed = 4 + 2 * capacity;
    let (output, output_ptr) = produce(heap, words_needed)?;
    let values_start = 3;
    let keys_tuple_start = values_start + capacity;
    let keys_start = keys_tuple_start + 1;
    output[0].write(MAP_HEADER_FLATMAP);
    output[1].write(0);
    output[2].write(bits(boxed(output_ptr.wrapping_add(keys_tuple_start))));
    output[keys_tuple_start].write(0);
    let (mut i1, mut i2, mut unused_size) = (0, 0, 0);
    {
        let (before_keys, keys_region) = output.split_at_mut(keys_start);
        let keys_output = &mut keys_region[..capacity];
        let values_output = &mut before_keys[values_start..values_start + capacity];
        let mut outputs = keys_output.iter_mut().zip(values_output.iter_mut());
        while i1 < n1 && i2 < n2 {
            let c = if ks1[i1] == ks2[i2] {
                Ordering::Equal
            } else {
                key_cmp(term(ks1[i1]), term(ks2[i2]))
            };
            match c {
                Ordering::Equal => {
                    let (key_output, value_output) = outputs.next().expect("merge output capacity");
                    key_output.write(ks2[i2]);
                    value_output.write(vs2[i2]);
                    i1 += 1;
                    i2 += 1;
                    unused_size += 1;
                }
                Ordering::Less => {
                    let (key_output, value_output) = outputs.next().expect("merge output capacity");
                    key_output.write(ks1[i1]);
                    value_output.write(vs1[i1]);
                    i1 += 1;
                }
                Ordering::Greater => {
                    let (key_output, value_output) = outputs.next().expect("merge output capacity");
                    key_output.write(ks2[i2]);
                    value_output.write(vs2[i2]);
                    i2 += 1;
                }
            }
        }
        while i1 < n1 {
            let (key_output, value_output) = outputs.next().expect("merge output capacity");
            key_output.write(ks1[i1]);
            value_output.write(vs1[i1]);
            i1 += 1;
        }
        while i2 < n2 {
            let (key_output, value_output) = outputs.next().expect("merge output capacity");
            key_output.write(ks2[i2]);
            value_output.write(vs2[i2]);
            i2 += 1;
        }
    }
    let n = n1 + n2 - unused_size;
    output[1].write(n as u64);
    output[keys_tuple_start].write((n as u64) << 6);
    if unused_size > 0 {
        if n == n2 {
            // Reuse all of map2; adopt map1's literal key tuple when map2's is not.
            if n == n1 && keys1.is_literal() && !keys2.is_literal() {
                map2.flatmap_replace_keys(keys1);
            }
            let end = output_ptr.wrapping_add(words_needed);
            if heap.release_needs_filler(end, output_ptr) {
                output[0].write(heap_filler_header(words_needed));
            }
            heap.release(end, output_ptr);
            return Ok(map2);
        } else if n == n1 {
            output[2].write(bits(keys1));
            let release_from = values_start + n;
            let start = output_ptr.wrapping_add(release_from);
            let end = output_ptr.wrapping_add(words_needed);
            if heap.release_needs_filler(end, start) {
                output[release_from].write(heap_filler_header(words_needed - release_from));
            }
            heap.release(end, start);
            return Ok(boxed(output_ptr));
        } else {
            output[values_start + n].write(heap_filler_header(unused_size));
            let release_from = keys_start + n;
            let start = output_ptr.wrapping_add(release_from);
            let end = output_ptr.wrapping_add(words_needed);
            if heap.release_needs_filler(end, start) {
                output[release_from].write(heap_filler_header(words_needed - release_from));
            }
            heap.release(end, start);
        }
    }
    let merged = boxed(output_ptr);
    if n > LIMIT {
        let (ks, vs, _) = flatmap_kv(merged);
        return hashmap_from_pairs(
            ks.iter()
                .copied()
                .zip(vs.iter().copied())
                .map(|(key, value)| (term(key), term(value))),
            heap,
        );
    }
    Ok(merged)
}

/// One level of the parallel HAMT walk (`struct HashmapMergePStackType`).
///
/// Port of erts/emulator/beam/erl_map.c:1467-1476, OTP-29.1.1. `srcA`/`srcB`
/// are pointers into the parent's child words, while the root terms begin in the
/// first frame's node fields.
struct Frame {
    node_a: Term,
    node_b: Term,
    src_a: HamtCursor,
    src_b: HamtCursor,
    abm: u32,
    bbm: u32,
    rbm: u32,
    /// `&1`: unique A content in this node; `&2`: unique B content.
    mix: u8,
    ix: usize,
    children: HamtChildren,
}

impl Frame {
    fn new(node_a: Term, node_b: Term, src_a: HamtCursor, src_b: HamtCursor) -> Self {
        Self {
            node_a,
            node_b,
            src_a,
            src_b,
            abm: 0,
            bbm: 0,
            rbm: 0,
            mix: 0,
            ix: 0,
            children: HamtChildren::new(),
        }
    }
}

/// Saved state of a yielding HAMT merge (`HashmapMergeContext`).
///
/// Port of erts/emulator/beam/erl_map.c:1478-1486, OTP-29.1.1. It holds heap
/// terms, so the owning process must not collect garbage while it is saved
/// (erts clears the GC state while trapped).
pub struct HashmapMergeContext {
    size: usize,
    lvl: usize,
    stack: WStack<Frame, 4>,
    label: MergeLabel,
}
impl std::fmt::Debug for HashmapMergeContext {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HashmapMergeContext")
            .field("size", &self.size)
            .field("lvl", &self.lvl)
            .field("label", &self.label)
            .finish()
    }
}

impl HashmapMergeContext {
    // Port of erts/emulator/beam/erl_map.c:1592-1606 (first call setup), OTP-29.1.1.
    pub fn new(map_a: Term, map_b: Term, swap_args: bool) -> Self {
        let (src_a, src_b) = if swap_args {
            (map_b, map_a)
        } else {
            (map_a, map_b)
        };
        let mut stack = WStack::new();
        stack.push(Frame::new(
            src_a,
            src_b,
            HamtCursor::empty(),
            HamtCursor::empty(),
        ));
        Self {
            size: hashmap_size(map_a) + hashmap_size(map_b),
            lvl: 0,
            stack,
            label: MergeLabel::Recurse,
        }
    }
}

// Port of erts/emulator/beam/erl_map.c:1510-1555 (merge_collision_node), OTP-29.1.1.
fn merge_collision_node<H: HeapAlloc + ?Sized>(
    src_a: HamtCursor,
    sz_a: usize,
    src_b: HamtCursor,
    sz_b: usize,
    map_size: &mut usize,
    heap: &mut H,
) -> Result<Term, TermError> {
    debug_assert!(sz_a >= 1 && sz_b >= 1);
    let capacity = 1 + sz_a + sz_b;
    let (words, ptr) = produce(heap, capacity)?;
    let mut out = 1;
    let (mut ia, mut ib) = (0, 0);
    while ia < sz_a && ib < sz_b {
        let a = src_a.get_at(ia);
        let b = src_b.get_at(ib);
        let key_a = leaf(a).0;
        let key_b = leaf(b).0;
        match exact_cmp(key_a, key_b, false) {
            Ordering::Less => {
                words[out].write(bits(a));
                out += 1;
                ia += 1;
            }
            order => {
                words[out].write(bits(b));
                out += 1;
                ib += 1;
                if order == Ordering::Equal {
                    ia += 1;
                    *map_size -= 1;
                }
            }
        }
    }
    while ia < sz_a {
        words[out].write(bits(src_a.get_at(ia)));
        out += 1;
        ia += 1;
    }
    while ib < sz_b {
        words[out].write(bits(src_b.get_at(ib)));
        out += 1;
        ib += 1;
    }
    let arity = out - 1;
    debug_assert!(arity >= 2);
    words[0].write((arity as u64) << 6);
    if out < capacity {
        let start = ptr.wrapping_add(out);
        let end = ptr.wrapping_add(capacity);
        if heap.release_needs_filler(end, start) {
            words[out].write(heap_filler_header(capacity - out));
        }
        heap.release(end, start);
    }
    Ok(boxed(ptr))
}

/// Reductions-to-work factor of the HAMT merge.
///
/// Port of erts/emulator/beam/erl_map.c:1508 (MAP_MERGE_LOOP_FACTOR), OTP-29.1.1.
pub const MAP_MERGE_LOOP_FACTOR: isize = 8;

#[derive(Clone, Copy, Debug)]
enum MergeLabel {
    Recurse,
    MergeNodes,
    ResumeFromTrap,
}

/// Continue a HAMT merge with `reds` loop iterations of budget. Returns the
/// merged map, or `None` when the budget ran out and the call must trap.
///
/// Port of erts/emulator/beam/erl_map.c:1558-1861 (hashmap_merge), OTP-29.1.1.
/// Runtime callers use the process heap factory, which grows a heap fragment when
/// the young heap cannot hold the allocation. Finite test heaps can still fail.
pub fn hashmap_merge<H: HeapAlloc + ?Sized>(
    ctx: &mut HashmapMergeContext,
    reds: &mut isize,
    heap: &mut H,
) -> MapResult<Option<Term>> {
    hashmap_merge_loop(ctx, reds, heap).map_err(|_| MapError::Allocation)
}

fn hashmap_merge_loop<H: HeapAlloc + ?Sized>(
    ctx: &mut HashmapMergeContext,
    reds: &mut isize,
    heap: &mut H,
) -> Result<Option<Term>, TermError> {
    let mut res = Term::NON_VALUE;
    let (mut coll_sz_a, mut coll_sz_b) = (0, 0);
    let mut label = ctx.label;
    // `lvl` is the active stack index; the stack's `sp` is its initialized high-water mark.
    // Port of `PSTACK_TOP` and `ctx->lvl` in erl_map.c:1584-1599, OTP-29.1.1.
    let mut cursor = ctx.stack.cursor_at(ctx.lvl);
    let mut loop_reds = *reds;
    'traverse: loop {
        match label {
            MergeLabel::Recurse => {
                // Port of the `recurse` label in erl_map.c:1608-1679, OTP-29.1.1.
                let lvl = ctx.lvl;
                let sp = cursor.top_mut();
                if lvl != 0 {
                    sp.node_a = sp.src_a.current();
                    sp.node_b = sp.src_b.current();
                }
                if sp.node_a == sp.node_b {
                    res = sp.node_a;
                    ctx.size -= if is_leaf(sp.node_b) {
                        1
                    } else {
                        hashmap_subtree_size(sp.node_b)
                    };
                } else {
                    if is_leaf(sp.node_a) {
                        let key_a = leaf(sp.node_a).0;
                        if is_leaf(sp.node_b) {
                            let key_b = leaf(sp.node_b).0;
                            if exact_eq(key_a, key_b) {
                                ctx.size -= 1;
                                res = sp.node_b;
                                // Values are assumed to differ; comparing them could be costly.
                                sp.mix = 2;
                                label = MergeLabel::MergeNodes;
                                continue 'traverse;
                            }
                        }
                        if lvl < HAMT_MAX_LEVEL {
                            let hash = arinsal_term::internal_hash(key_a) >> (4 * lvl);
                            sp.abm = 1 << (hash & 0xf);
                        } else {
                            coll_sz_a = 1;
                        }
                    } else {
                        let header = sp.node_a.header().expect("HAMT node");
                        if header & 63 == MAP {
                            match (header >> 6) & 3 {
                                HEAD_ARRAY => {
                                    debug_assert!(lvl < HAMT_MAX_LEVEL);
                                    sp.src_a =
                                        HamtCursor::from_words(&boxed_words(sp.node_a, 18)[2..]);
                                    sp.abm = 0xffff;
                                }
                                HEAD_BITMAP => {
                                    debug_assert!(lvl < HAMT_MAX_LEVEL);
                                    sp.abm = ((header >> 16) & 0xffff) as u32;
                                    sp.src_a = HamtCursor::from_words(
                                        &boxed_words(sp.node_a, 2 + sp.abm.count_ones() as usize)
                                            [2..],
                                    );
                                }
                                _ => {
                                    debug_assert!(lvl < HAMT_MAX_LEVEL);
                                    sp.abm = ((header >> 16) & 0xffff) as u32;
                                    sp.src_a = HamtCursor::from_words(
                                        &boxed_words(sp.node_a, 1 + sp.abm.count_ones() as usize)
                                            [1..],
                                    );
                                }
                            }
                        } else {
                            debug_assert_eq!(lvl, HAMT_MAX_LEVEL);
                            coll_sz_a = (header >> 6) as usize;
                            sp.src_a =
                                HamtCursor::from_words(&boxed_words(sp.node_a, 1 + coll_sz_a)[1..]);
                            debug_assert!(coll_sz_a >= 2);
                        }
                    }

                    if is_leaf(sp.node_b) {
                        let key_b = leaf(sp.node_b).0;
                        if lvl < HAMT_MAX_LEVEL {
                            let hash = arinsal_term::internal_hash(key_b) >> (4 * lvl);
                            sp.bbm = 1 << (hash & 0xf);
                        } else {
                            coll_sz_b = 1;
                        }
                    } else {
                        let header = sp.node_b.header().expect("HAMT node");
                        if header & 63 == MAP {
                            match (header >> 6) & 3 {
                                HEAD_ARRAY => {
                                    debug_assert!(lvl < HAMT_MAX_LEVEL);
                                    sp.src_b =
                                        HamtCursor::from_words(&boxed_words(sp.node_b, 18)[2..]);
                                    sp.bbm = 0xffff;
                                }
                                HEAD_BITMAP => {
                                    debug_assert!(lvl < HAMT_MAX_LEVEL);
                                    sp.bbm = ((header >> 16) & 0xffff) as u32;
                                    sp.src_b = HamtCursor::from_words(
                                        &boxed_words(sp.node_b, 2 + sp.bbm.count_ones() as usize)
                                            [2..],
                                    );
                                }
                                _ => {
                                    debug_assert!(lvl < HAMT_MAX_LEVEL);
                                    sp.bbm = ((header >> 16) & 0xffff) as u32;
                                    sp.src_b = HamtCursor::from_words(
                                        &boxed_words(sp.node_b, 1 + sp.bbm.count_ones() as usize)
                                            [1..],
                                    );
                                }
                            }
                        } else {
                            debug_assert_eq!(lvl, HAMT_MAX_LEVEL);
                            coll_sz_b = (header >> 6) as usize;
                            sp.src_b =
                                HamtCursor::from_words(&boxed_words(sp.node_b, 1 + coll_sz_b)[1..]);
                            debug_assert!(coll_sz_b >= 2);
                        }
                    }
                }
                label = MergeLabel::MergeNodes;
            }
            MergeLabel::MergeNodes => {
                // Port of the `merge_nodes` label in erl_map.c:1682-1724, OTP-29.1.1.
                if !res.is_non_value() {
                    if ctx.lvl == 0 {
                        debug_assert_eq!(hashmap_size(res), ctx.size);
                        *reds = loop_reds;
                        return Ok(Some(res));
                    }
                    ctx.lvl -= 1;
                    let child_mix = cursor.top_mut().mix;
                    cursor.retreat();
                    let parent = cursor.top_mut();
                    parent.children.write(&mut parent.ix, bits(res));
                    parent.mix |= child_mix;
                    res = Term::NON_VALUE;
                    if parent.rbm != 0 {
                        parent.src_a.advance();
                        parent.src_b.advance();
                    }
                } else if ctx.lvl < HAMT_MAX_LEVEL {
                    let sp = cursor.top_mut();
                    sp.ix = 0;
                    sp.rbm = sp.abm | sp.bbm;
                    debug_assert!(!(sp.rbm == 0 && ctx.lvl > 0));
                } else {
                    let sp = cursor.top_mut();
                    res = match merge_collision_node(
                        sp.src_a,
                        coll_sz_a,
                        sp.src_b,
                        coll_sz_b,
                        &mut ctx.size,
                        heap,
                    ) {
                        Ok(term) => term,
                        Err(error) => {
                            *reds = loop_reds;
                            return Err(error);
                        }
                    };
                    sp.mix = 3;
                    coll_sz_a = 0;
                    coll_sz_b = 0;
                    continue 'traverse;
                }
                loop_reds -= 1;
                if loop_reds <= 0 {
                    debug_assert!(coll_sz_a == 0 && coll_sz_b == 0);
                    *reds = loop_reds;
                    ctx.label = MergeLabel::ResumeFromTrap;
                    return Ok(None);
                }
                label = MergeLabel::ResumeFromTrap;
            }
            MergeLabel::ResumeFromTrap => {
                // Port of the `resume_from_trap` label in erl_map.c:1727-1804.
                let lvl = ctx.lvl;
                let sp = cursor.top_mut();
                while sp.rbm != 0 {
                    let next = sp.rbm & (sp.rbm - 1);
                    let bit = sp.rbm ^ next;
                    sp.rbm = next;
                    if sp.abm & bit != 0 {
                        if sp.bbm & bit != 0 {
                            let (src_a, src_b) = (sp.src_a, sp.src_b);
                            ctx.lvl += 1;
                            if ctx.lvl == cursor.len() {
                                cursor.push(Frame::new(Term::NIL, Term::NIL, src_a, src_b));
                            } else {
                                cursor.advance();
                                let child = cursor.top_mut();
                                child.src_a = src_a;
                                child.src_b = src_b;
                                child.mix = 0;
                            }
                            label = MergeLabel::Recurse;
                            continue 'traverse;
                        }
                        sp.children.write(&mut sp.ix, bits(sp.src_a.next()));
                        sp.mix |= 1;
                    } else {
                        debug_assert!(sp.bbm & bit != 0);
                        sp.children.write(&mut sp.ix, bits(sp.src_b.next()));
                        sp.mix |= 2;
                    }
                }
                res = match sp.mix {
                    0 | 1 => sp.node_a,
                    2 => sp.node_b,
                    3 => {
                        debug_assert_eq!(sp.ix, (sp.abm | sp.bbm).count_ones() as usize);
                        let bitmap = u64::from(sp.abm | sp.bbm);
                        let header_words = if lvl == 0 { 2 } else { 1 };
                        // Port of HAllocX(..., HALLOC_EXTRA) in erl_map.c:1783-1790.
                        let (words, ptr) =
                            match produce_with_extra(heap, header_words + sp.ix, HALLOC_EXTRA) {
                                Ok(allocation) => allocation,
                                Err(error) => {
                                    *reds = loop_reds;
                                    return Err(error);
                                }
                            };
                        if lvl == 0 {
                            words[0].write(if sp.ix == 16 {
                                super::header(HEAD_ARRAY, 0xffff)
                            } else {
                                super::header(HEAD_BITMAP, bitmap as u16)
                            });
                            words[1].write(ctx.size as u64);
                        } else {
                            words[0].write(super::header(NODE_BITMAP, bitmap as u16));
                        }
                        // Port of sys_memcpy(hp, sp->array, sp->ix * sizeof(Eterm)),
                        // erl_map.c:1793, OTP-29.1.1.
                        words[header_words..header_words + sp.ix]
                            .write_copy_of_slice(sp.children.prefix(sp.ix));
                        boxed(ptr)
                    }
                    mix => unreachable!("strange mix {mix}"),
                };
                label = MergeLabel::MergeNodes;
            }
        }
    }
}

/// The `hashmap_from_unsorted_array` half of `map_merge_mixed`: the flatmap `flat` as a HAMT, or
/// `None` for an empty flatmap (erts returns the tree itself then). The caller continues with
/// `hashmap_merge` on the result and the tree.
// Port of erts/emulator/beam/erl_map.c:1428-1465 (map_merge_mixed), OTP-29.1.1.
pub fn map_merge_mixed_hashmap<H: HeapAlloc + ?Sized>(
    flat: Term,
    heap: &mut H,
) -> Result<Option<Term>, TermError> {
    let (ks, vs, _) = flatmap_kv(flat);
    if ks.is_empty() {
        return Ok(None);
    }
    let pairs = ks.iter().zip(vs).map(|(&k, &v)| (term(k), term(v)));
    hashmap_from_pairs(pairs, heap).map(Some)
}

/// `maps:merge/2` without yielding; right values win. The library form of `maps_merge_2`
/// for callers that have no process to trap.
// Port of erts/emulator/beam/erl_map.c:1257-1284 (maps_merge_2), OTP-29.1.1.
pub fn merge<H: HeapAlloc + ?Sized>(left: Term, right: Term, heap: &mut H) -> MapResult<Term> {
    fn kind(map: Term) -> MapResult<bool> {
        match map.header() {
            Some(header) if header & 63 == MAP => Ok(header & 0xc0 != 0),
            _ => Err(MapError::Badmap(map)),
        }
    }
    let (left_hashmap, right_hashmap) = (kind(left)?, kind(right)?);
    if left == right {
        return Ok(left);
    }
    let (a, b, swap) = match (left_hashmap, right_hashmap) {
        (false, false) => return allocation_result(flatmap_merge(left, right, heap)),
        (true, true) => (left, right, false),
        (false, true) => match allocation_result(map_merge_mixed_hashmap(left, heap))? {
            Some(map) => (map, right, false),
            None => return Ok(right),
        },
        (true, false) => match allocation_result(map_merge_mixed_hashmap(right, heap))? {
            Some(map) => (map, left, true),
            None => return Ok(left),
        },
    };
    let mut ctx = HashmapMergeContext::new(a, b, swap);
    let mut reds = isize::MAX;
    Ok(hashmap_merge(&mut ctx, &mut reds, heap)?.expect("unbounded merge completes"))
}

// Port of erts/emulator/beam/erl_map.c:367-472 (flatmap_from_validated_list), OTP-29.1.1.
// `allocated` is the validated list length (`size` before the sort shrinks it).
// HAlloc `3 + 1 + 2 * allocated` words, insertion-sort into that block, then
// HRelease duplicate value slots and write a heap filler over unused key slots.
fn flatmap_from_validated_list<H: HeapAlloc + ?Sized>(
    allocated: usize,
    pairs: impl Iterator<Item = (Term, Term)>,
    heap: &mut H,
) -> Result<Term, TermError> {
    super::raw::flatmap_from_validated_list(allocated, pairs, heap)
}

// Port of erts/emulator/beam/erl_map.c:482-591 (hashmap_from_validated_list), OTP-29.1.1.
fn hashmap_from_validated_list<H: HeapAlloc + ?Sized>(
    pairs: impl ExactSizeIterator<Item = (Term, Term)>,
    heap: &mut H,
) -> Result<Term, TermError> {
    let res = hashmap_from_pairs(pairs, heap)?;
    flatmap_if_small(res, heap)
}

/// Duplicates may have shrunk a built HAMT to a flatmap's size (erts_validate_and_sort_flatmap).
///
/// Port of erts/emulator/beam/erl_map.c:555-588 (tail of hashmap_from_validated_list),
/// OTP-29.1.1.
fn flatmap_if_small<H: HeapAlloc + ?Sized>(res: Term, heap: &mut H) -> Result<Term, TermError> {
    if hashmap_size(res) > LIMIT {
        return Ok(res);
    }
    // Port of erl_map.c:555-588 (`hashmap_from_validated_list`): write the
    // iterator entries into the final flatmap block, then sort key/value slots
    // in place with erts_validate_and_sort_flatmap (erl_map.c:3187-3212).
    let size = hashmap_size(res);
    let words = 4 + 2 * size;
    let (block, ptr) = arinsal_term::alloc_terms(heap, words)?;
    block[0] = term((size as u64) << 6);
    let map_at = 1 + size;
    block[map_at] = term(MAP_HEADER_FLATMAP);
    block[map_at + 1] = term(size as u64);
    block[map_at + 2] = term(ptr as u64 | 2);
    let (before_values, values) = block.split_at_mut(4 + size);
    let keys = &mut before_values[1..1 + size];
    let values = &mut values[..size];
    let mut iter = arinsal_term::MapReverseIter::new(res).expect("hashmap result");
    for (key, value) in keys.iter_mut().zip(values.iter_mut()) {
        let (next_key, next_value) = iter.next().expect("hashmap size matches iterator");
        *key = next_key;
        *value = next_value;
    }
    assert!(iter.next().is_none());

    for index in 1..size {
        let mut at = index;
        while at > 0 && key_cmp(keys[at], keys[at - 1]) == Ordering::Less {
            keys.swap(at, at - 1);
            values.swap(at, at - 1);
            at -= 1;
        }
    }
    Ok(boxed(ptr.wrapping_add(map_at)))
}

/// Yielding `hashmap_from_validated_list` from the point where the input list has been walked
/// into hashed entries.
///
/// Port of erts/emulator/beam/erl_map.c:482-591 as transformed by YCF, OTP-29.1.1.
pub struct HashmapFromPairs {
    leaves: Option<arinsal_term::ConsListBuilder>,
    entries: Vec<arinsal_term::HxNode>,
    build: Option<arinsal_term::HashmapBuild>,
}

impl HashmapFromPairs {
    /// Reserve the `[Key | Value]` leaves and hash-record array for `size` entries.
    /// Port of `HAlloc(2 * size)` and the `hxnode_t` allocation in
    /// `erts/emulator/beam/erl_map.c:508-512`, OTP-29.1.1.
    #[inline(always)]
    pub fn new<H: HeapAlloc + ?Sized>(size: usize, heap: &mut H) -> MapResult<Self> {
        let leaves = arinsal_term::TermBuilder::new(heap)
            .reserve_cons_list(size)
            .map_err(|_| MapError::Allocation)?;
        Ok(Self {
            leaves: Some(leaves),
            entries: Vec::with_capacity(size),
            build: None,
        })
    }

    /// Hash one validated pair and fill its leaf in the reserved heap block.
    /// Port of `hashmap_restore_hash` and leaf setup in `erl_map.c:513-531`, OTP-29.1.1.
    #[inline(always)]
    pub fn push(&mut self, key: Term, value: Term) -> MapResult<()> {
        let hx = arinsal_term::hashmap_key_hash(key);
        let leaves = self.leaves.as_mut().expect("leaf phase is active");
        let val = leaves
            .cons_cell(key, value)
            .map_err(|_| MapError::Allocation)?;
        let index = self.entries.len();
        self.entries.push(arinsal_term::HxNode {
            hx,
            skip: 1,
            i: index,
            val,
        });
        Ok(())
    }

    /// Fill several leaves while the caller's validated input cursor advances.
    /// Port of the `while (is_list(item))` leaf loop at erl_map.c:513-531,
    /// OTP-29.1.1.
    #[inline(always)]
    pub fn push_chunk(
        &mut self,
        count: usize,
        pairs: impl Iterator<Item = (Term, Term)>,
    ) -> MapResult<()> {
        let entries = &mut self.entries;
        self.leaves
            .as_mut()
            .expect("leaf phase is active")
            .fill_cons_cells_with(count, pairs, |index, key, _, leaf| {
                entries.push(arinsal_term::HxNode::new(key, leaf, index));
            })
            .map_err(|_| MapError::Allocation)
    }

    /// Finish leaf setup and begin the structural HAMT build.
    #[inline(always)]
    pub fn finish_leaves(&mut self) {
        self.leaves
            .take()
            .expect("leaf phase is active")
            .finish_cells()
            .expect("all reserved hashmap leaves were filled");
        self.build = Some(arinsal_term::HashmapBuild::new(std::mem::take(
            &mut self.entries,
        )));
    }

    /// Continue with `reds` reductions left; the finished map, or `None` after a yield.
    pub fn step<H: HeapAlloc + ?Sized>(
        &mut self,
        reds: &mut i64,
        heap: &mut H,
        random: &mut impl FnMut() -> u32,
    ) -> MapResult<Option<Term>> {
        let Some(res) = self
            .build
            .as_mut()
            .expect("leaf setup finished")
            .step(reds, heap, random)
            .map_err(|_| MapError::Allocation)?
        else {
            return Ok(None);
        };
        flatmap_if_small(res, heap)
            .map(Some)
            .map_err(|_| MapError::Allocation)
    }
}

/// `maps:from_list/1` over validated pairs; later duplicates win.
///
/// Port of erts/emulator/beam/erl_map.c:317-366 (maps_from_list_1_helper), OTP-29.1.1.
pub fn from_list<H: HeapAlloc + ?Sized>(pairs: &[(Term, Term)], heap: &mut H) -> MapResult<Term> {
    allocation_result(if pairs.len() > LIMIT {
        hashmap_from_validated_list(pairs.iter().copied(), heap)
    } else {
        flatmap_from_validated_list(pairs.len(), pairs.iter().copied(), heap)
    })
}

/// The flatmap branch of `maps:from_list/1` and `maps:from_keys/2` over at most
/// `MAP_SMALL_MAP_LIMIT` validated pairs; later duplicates win.
///
/// `size` is the validated list length (erl_map.c:367 `size`, before duplicates
/// shrink the map). `pairs` yields exactly `size` elements.
///
/// Port of erts/emulator/beam/erl_map.c:367-472 (flatmap_from_validated_list), OTP-29.1.1.
pub fn from_small_pairs<H: HeapAlloc + ?Sized>(
    size: usize,
    pairs: impl Iterator<Item = (Term, Term)>,
    heap: &mut H,
) -> MapResult<Term> {
    allocation_result(flatmap_from_validated_list(size, pairs, heap))
}

/// `maps:from_keys/2`.
///
/// Port of erts/emulator/beam/erl_map.c:278-309 (maps_from_keys_2_helper), OTP-29.1.1.
pub fn from_keys<H: HeapAlloc + ?Sized>(
    keys: &[Term],
    value: Term,
    heap: &mut H,
) -> MapResult<Term> {
    allocation_result({
        let pairs = keys.iter().map(|&key| (key, value));
        if keys.len() > LIMIT {
            hashmap_from_validated_list(pairs, heap)
        } else {
            flatmap_from_validated_list(keys.len(), pairs, heap)
        }
    })
}
