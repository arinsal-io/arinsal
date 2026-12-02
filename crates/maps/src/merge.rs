//! `maps:merge/2`, `maps:from_list/1` and `maps:from_keys/2` as erts builds
//! them: single-pass flatmap merge, structural HAMT merge with node reuse and
//! reduction-bounded yielding, and hash-sorted bulk HAMT construction.
// Port of erts/emulator/beam/erl_map.c, OTP-29.1.1.

use super::{LIMIT, MAP, MAP_HEADER_FLATMAP, MapError, MapResult, bits, boxed, key_cmp, term};
use crate::raw::{HamtCursor, HashmapMergeFrame, merge_collision_node};
use arinsal_alloc::typed::ErtsAlcType;
use arinsal_term::raw::pstack::{PStack, SavedPStack};
use arinsal_term::{HeapAlloc, Term, TermBuilder, TermError, WStack, exact_eq};
use std::cmp::Ordering;
use std::mem::MaybeUninit;

// Port of erts/emulator/beam/erl_map.h:220 (HAMT_MAX_LEVEL), OTP-29.1.1.
const HAMT_MAX_LEVEL: usize = 16;
pub(crate) const HEAD_ARRAY: u64 = 2;
pub(crate) const HEAD_BITMAP: u64 = 3;
pub(crate) const NODE_BITMAP: u64 = 1;
// Port of erts/emulator/beam/erl_map.c:112 (HALLOC_EXTRA), OTP-29.1.1.
pub(crate) const HALLOC_EXTRA: usize = 200;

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
) -> (&'a mut [MaybeUninit<u64>], *mut u64) {
    let ptr = heap.alloc_halloc(words);
    (uninitialized_words(ptr, words), ptr)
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
// The iterator uses the index and node words from hashmap_iterator_init / hashmap_iterator_next.
fn hashmap_subtree_size(node: Term) -> usize {
    let mut stack = WStack::<u64, 16>::new();
    stack.push(bits(Term::NON_VALUE));
    stack.push(0);
    stack.push(bits(node));
    let mut size = 0;
    loop {
        let mut node = term(stack.pop().expect("subtree iterator end marker"));
        if node.is_non_value() {
            return size;
        }
        let mut index = stack.pop().expect("subtree iterator node index") as usize;
        loop {
            let children = match node_view(node) {
                NodeView::Bitmap(children) | NodeView::Collision(children) => children,
            };
            let Some(&child) = children.get(index) else {
                break;
            };
            stack.push((index + 1) as u64);
            stack.push(bits(node));
            node = term(child);
            if is_leaf(node) {
                size += 1;
                break;
            }
            index = 0;
        }
    }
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
) -> Term {
    // Port of erts/emulator/beam/erl_map.c:379-457 (heap layout), OTP-29.1.1.
    let n = ks.len();
    if n == 0 {
        return super::empty_flatmap(heap);
    }
    let (slice, ptr) = produce(heap, 4 + 2 * n);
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
    term(ptr.wrapping_add(1 + n) as u64 | 2)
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
) -> Term {
    if size == 0 {
        return super::empty_flatmap(heap);
    }
    let words = 4 + 2 * size;
    let (block, ptr) = arinsal_term::alloc_terms(heap, words);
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
    term(ptr.wrapping_add(map_at) as u64 | 2)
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
    let mut random = || arinsal_erts_process::sched_random::erts_sched_local_random(0);
    Ok(
        arinsal_term::hashmap_from_unsorted_array_with_random(&mut hxns, false, heap, &mut random)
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
    let (output, output_ptr) = produce(heap, words_needed);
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

/// Saved state of a yielding HAMT merge (`HashmapMergeContext`).
///
/// Port of erts/emulator/beam/erl_map.c:1478-1486, OTP-29.1.1. It holds heap
/// terms, so the owning process must not collect garbage while it is saved
/// (erts clears the GC state while trapped).
#[repr(C)]
pub struct HashmapMergeContext {
    size: usize,
    lvl: u32,
    /// Magic reference for the saved context, initialized on the first trap.
    pub trap_bin: Term,
    pstack: SavedPStack<HashmapMergeFrame>,
}

impl Default for HashmapMergeContext {
    fn default() -> Self {
        Self {
            size: 0,
            lvl: 0,
            trap_bin: Term::NON_VALUE,
            pstack: SavedPStack::default(),
        }
    }
}

impl HashmapMergeContext {
    /// `PSTACK_SAVE` at the merge's trap label, after the process has disabled GC.
    pub fn save_stack(&mut self, stack: HashmapMergePStack<'_>) {
        stack.save(&mut self.pstack);
    }
}

/// `PSTACK_DECLARE(s, 4)` for the two-HAMT merge.
pub type HashmapMergePStack<'a> = PStack<'a, HashmapMergeFrame, 4>;

impl std::fmt::Debug for HashmapMergeContext {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HashmapMergeContext")
            .field("size", &self.size)
            .field("lvl", &self.lvl)
            .finish()
    }
}

/// Reductions-to-work factor of the HAMT merge.
///
/// Port of erts/emulator/beam/erl_map.c:1508 (MAP_MERGE_LOOP_FACTOR), OTP-29.1.1.
pub const MAP_MERGE_LOOP_FACTOR: isize = 8;

// Port of erts/emulator/beam/erl_map.c:1640-1699 (hashmap_merge, boxed input), OTP-29.1.1.
#[inline(always)]
fn open_merge_node(
    src: &mut HamtCursor,
    node: Term,
    bitmap: &mut MaybeUninit<u32>,
    collision_size: &mut usize,
    level: usize,
) {
    const SUBTAG_MASK: u64 = 0xfc;
    const HEAD_ARRAY_SUBTAG: u64 = MAP | (HEAD_ARRAY << 6);
    const HEAD_BITMAP_SUBTAG: u64 = MAP | (HEAD_BITMAP << 6);
    const NODE_BITMAP_SUBTAG: u64 = MAP | (NODE_BITMAP << 6);

    let header = src.open_node(node);
    match header & SUBTAG_MASK {
        HEAD_ARRAY_SUBTAG => {
            debug_assert!(level < HAMT_MAX_LEVEL);
            src.advance();
            bitmap.write(0xffff);
        }
        HEAD_BITMAP_SUBTAG | NODE_BITMAP_SUBTAG => {
            debug_assert!(level < HAMT_MAX_LEVEL);
            if header & SUBTAG_MASK == HEAD_BITMAP_SUBTAG {
                src.advance();
            }
            bitmap.write(u32::from((header >> 16) as u16));
        }
        _ => {
            debug_assert_eq!(level, HAMT_MAX_LEVEL);
            debug_assert_eq!(header & 63, 0);
            *collision_size = (header >> 6) as usize;
            debug_assert!(*collision_size >= 2);
        }
    }
}

// Port of erts/emulator/beam/erl_map.c:1608-1702 (hashmap_merge, recurse), OTP-29.1.1.
#[inline(always)]
fn merge_recurse(
    sp: &mut HashmapMergeFrame,
    ctx: &mut HashmapMergeContext,
    coll_sz_a: &mut usize,
    coll_sz_b: &mut usize,
) -> Term {
    let node_a = sp.src_a.current();
    let node_b = sp.src_b.current();
    sp.set_nodes(node_a, node_b);

    if node_a == node_b {
        ctx.size -= if is_leaf(node_b) {
            1
        } else {
            hashmap_subtree_size(node_b)
        };
        return node_a;
    }

    let level = ctx.lvl as usize;
    if is_leaf(node_a) {
        let key_a = leaf(node_a).0;
        if is_leaf(node_b) && exact_eq(key_a, leaf(node_b).0) {
            ctx.size -= 1;
            // Assume the values differ to avoid comparing possibly large subterms.
            sp.mix = 2;
            return node_b;
        }
        if level < HAMT_MAX_LEVEL {
            let hash = arinsal_term::internal_hash(key_a) >> (4 * level);
            sp.abm.write(1 << (hash & 0xf));
        } else {
            *coll_sz_a = 1;
        }
    } else {
        open_merge_node(&mut sp.src_a, node_a, &mut sp.abm, coll_sz_a, level);
    }

    if is_leaf(node_b) {
        let key_b = leaf(node_b).0;
        if level < HAMT_MAX_LEVEL {
            let hash = arinsal_term::internal_hash(key_b) >> (4 * level);
            sp.bbm.write(1 << (hash & 0xf));
        } else {
            *coll_sz_b = 1;
        }
    } else {
        open_merge_node(&mut sp.src_b, node_b, &mut sp.bbm, coll_sz_b, level);
    }
    Term::NON_VALUE
}

/// Run a HAMT merge slice on a standalone heap and save its stack when it yields.
// Port of erts/emulator/beam/erl_map.c:1558-1850 (hashmap_merge), OTP-29.1.1.
pub fn hashmap_merge<H: HeapAlloc + ?Sized>(
    maps: [Term; 2],
    swap_args: bool,
    ctx: &mut HashmapMergeContext,
    reds: &mut isize,
    heap: &mut H,
) -> Option<Term> {
    let mut default = [const { MaybeUninit::uninit() }; 4];
    let mut stack = PStack::declare(&mut default);
    stack.change_allocator(ErtsAlcType::SAVED_ESTACK);
    let result = hashmap_merge_walk(maps, swap_args, ctx, reds, &mut stack, heap);
    if result.is_none() {
        ctx.save_stack(stack);
    }
    result
}

/// Walk both HAMTs until done or out of reductions. On a yield, the BIF saves the live PSTACK
/// after creating the magic reference and disabling collection.
// Port of erts/emulator/beam/erl_map.c:1558-1804 (hashmap_merge), OTP-29.1.1.
pub fn hashmap_merge_walk<H: HeapAlloc + ?Sized>(
    [map_a, map_b]: [Term; 2],
    swap_args: bool,
    ctx: &mut HashmapMergeContext,
    reds: &mut isize,
    stack: &mut HashmapMergePStack<'_>,
    heap: &mut H,
) -> Option<Term> {
    let root_a = bits(map_a);
    let root_b = bits(map_b);
    let (mut coll_sz_a, mut coll_sz_b) = (0, 0);
    let mut loop_reds = *reds;
    let result = 'walk: {
        let mut sp = if stack.restore(&mut ctx.pstack) {
            stack.top_mut().expect("saved merge frame")
        } else {
            let (src_a, src_b) = if swap_args {
                (&root_b, &root_a)
            } else {
                (&root_a, &root_b)
            };
            let sp = stack.push(HashmapMergeFrame::new(
                HamtCursor::from_root(src_a),
                HamtCursor::from_root(src_b),
            ));
            ctx.size = hashmap_size(map_a) + hashmap_size(map_b);
            ctx.lvl = 0;
            let res = merge_recurse(sp, ctx, &mut coll_sz_a, &mut coll_sz_b);
            if !res.is_non_value() {
                break 'walk Some(res);
            }
            sp.start_children();
            loop_reds -= 1;
            if loop_reds <= 0 {
                break 'walk None;
            }
            sp
        };

        loop {
            // resume_from_trap: both bitmaps are open and the next step is a child scan.
            let mut res = 'scan: {
                let (abm, bbm) = sp.bitmaps();
                while sp.pending() != 0 {
                    let rbm = sp.pending();
                    let next = rbm & (rbm - 1);
                    let bit = rbm ^ next;
                    sp.rbm.write(next);
                    if abm & bit != 0 {
                        if bbm & bit != 0 {
                            let (src_a, src_b) = (sp.src_a, sp.src_b);
                            ctx.lvl += 1;
                            sp = stack.push(HashmapMergeFrame::new(src_a, src_b));
                            break 'scan merge_recurse(sp, ctx, &mut coll_sz_a, &mut coll_sz_b);
                        }
                        let child = sp.src_a.next();
                        sp.append_child(bits(child));
                        sp.mix |= 1;
                    } else {
                        debug_assert!(bbm & bit != 0);
                        let child = sp.src_b.next();
                        sp.append_child(bits(child));
                        sp.mix |= 2;
                    }
                }
                match sp.mix {
                    0 | 1 => sp.nodes()[0],
                    2 => sp.nodes()[1],
                    3 => sp.alloc_node(ctx.lvl as usize, ctx.size, heap),
                    mix => unreachable!("strange mix {mix}"),
                }
            };

            // merge_nodes: finish this subtree or open the next pair of bitmaps.
            loop {
                if !res.is_non_value() {
                    if ctx.lvl == 0 {
                        break 'walk Some(res);
                    }
                    ctx.lvl -= 1;
                    let child_mix = sp.mix;
                    sp = stack.pop().expect("parent merge frame");
                    sp.append_child(bits(res));
                    sp.mix |= child_mix;
                    if sp.pending() != 0 {
                        sp.src_a.advance();
                        sp.src_b.advance();
                    }
                } else if (ctx.lvl as usize) < HAMT_MAX_LEVEL {
                    sp.start_children();
                    debug_assert_ne!(sp.pending(), 0);
                } else {
                    res = merge_collision_node(
                        sp.src_a,
                        coll_sz_a,
                        sp.src_b,
                        coll_sz_b,
                        &mut ctx.size,
                        heap,
                    );
                    sp.mix = 3;
                    coll_sz_a = 0;
                    coll_sz_b = 0;
                    continue;
                }
                break;
            }

            loop_reds -= 1;
            if loop_reds <= 0 {
                break 'walk None;
            }
        }
    };

    *reds = loop_reds;
    if let Some(res) = result {
        debug_assert_eq!(hashmap_size(res), ctx.size);
        debug_assert_eq!(hashmap_subtree_size(res), ctx.size);
    } else {
        debug_assert!(coll_sz_a == 0 && coll_sz_b == 0);
    }
    result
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
        if map.is_flatmap() {
            Ok(false)
        } else if map.is_hashmap_head() {
            Ok(true)
        } else {
            Err(MapError::Badmap(map))
        }
    }
    if left == right && left.is_map() {
        return Ok(left);
    }
    let (left_hashmap, right_hashmap) = (kind(left)?, kind(right)?);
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
    let mut ctx = HashmapMergeContext::default();
    let mut reds = isize::MAX;
    Ok(hashmap_merge([a, b], swap, &mut ctx, &mut reds, heap).expect("unbounded merge completes"))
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
    Ok(flatmap_if_small(res, heap))
}

/// Duplicates may have shrunk a built HAMT to a flatmap's size (erts_validate_and_sort_flatmap).
///
/// Port of erts/emulator/beam/erl_map.c:555-588 (tail of hashmap_from_validated_list),
/// OTP-29.1.1.
fn flatmap_if_small<H: HeapAlloc + ?Sized>(res: Term, heap: &mut H) -> Term {
    if hashmap_size(res) > LIMIT {
        return res;
    }
    // Port of erl_map.c:555-588 (`hashmap_from_validated_list`): write the
    // iterator entries into the final flatmap block, then sort key/value slots
    // in place with erts_validate_and_sort_flatmap (erl_map.c:3187-3212).
    let size = hashmap_size(res);
    let words = 4 + 2 * size;
    let (block, ptr) = arinsal_term::alloc_terms(heap, words);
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
    boxed(ptr.wrapping_add(map_at))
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
        Ok(Some(flatmap_if_small(res, heap)))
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
