//! The versions for aarch64 of functions whose loops are in `raw::aarch64`: the same results,
//! heap words and reductions (docs/runtime/arm-loops.md).

use crate::merge::{
    HAMT_MAX_LEVEL, HEAD_ARRAY, HEAD_BITMAP, HashmapMergeContext, HashmapMergePStack, NODE_BITMAP,
};
use crate::raw::{
    self, HamtCursor, HashmapMergeFrame, Scan, boxed, map_size, merge_collision_node, top_frame,
};
use crate::*;
use arinsal_term::raw::{HashMapNode, hashmap_subtree_size};
use std::mem::MaybeUninit;

/// Copy `keys` and `values` to the output up to the first pair of keys that has `key`, which is one
/// word, and return the place of the key. Two words a turn.
// Port of erts/emulator/beam/erl_map.c:1978-1999 (erts_maps_take), OTP-29.1.1.
#[inline(always)]
fn copy_until(
    key: Term,
    [keys, values]: [&[Term]; 2],
    [out_keys, out_values]: [&mut [MaybeUninit<u64>]; 2],
) -> Option<usize> {
    let (key_pairs, last_key) = keys.as_chunks::<2>();
    let pairs = key_pairs
        .iter()
        .zip(values.as_chunks::<2>().0)
        .zip(out_keys.as_chunks_mut::<2>().0)
        .zip(out_values.as_chunks_mut::<2>().0);
    let mut at = 0;
    for (((keys, values), out_keys), out_values) in pairs {
        *out_keys = keys.map(|key| MaybeUninit::new(key.tagged_word()));
        *out_values = values.map(|value| MaybeUninit::new(value.tagged_word()));
        if keys[0] == key {
            return Some(at);
        }
        if keys[1] == key {
            return Some(at + 1);
        }
        at += 2;
    }
    if let [last] = last_key {
        if *last == key {
            return Some(at);
        }
        out_keys[at].write(last.tagged_word());
        out_values[at].write(values[at].tagged_word());
    }
    None
}

/// Copy `keys` and `values` in one loop, two words of each a turn. Two calls of `memcpy` cost more
/// than the whole loop for most flatmaps.
#[inline(always)]
fn copy_pairs([keys, values]: [&[Term]; 2], [out_keys, out_values]: [&mut [MaybeUninit<u64>]; 2]) {
    let words = |terms: [Term; 2]| terms.map(|term| MaybeUninit::new(term.tagged_word()));
    let (key_pairs, last_key) = keys.as_chunks::<2>();
    let pairs = key_pairs
        .iter()
        .zip(values.as_chunks::<2>().0)
        .zip(out_keys.as_chunks_mut::<2>().0)
        .zip(out_values.as_chunks_mut::<2>().0);
    for (((keys, values), out_keys), out_values) in pairs {
        *out_keys = words(*keys);
        *out_values = words(*values);
    }
    if let [last] = last_key {
        let at = keys.len() - 1;
        out_keys[at].write(last.tagged_word());
        out_values[at].write(values[at].tagged_word());
    }
}

/// The flatmap branch of `erts_maps_take`: one pass that assumes the key exists, copying the
/// other keys and values as it searches, and releases the output when it does not.
// Port of erts/emulator/beam/erl_map.c:1947-2033 (erts_maps_take), OTP-29.1.1.
pub(crate) fn flatmap_take<H: HeapAlloc + ?Sized>(
    map: Term,
    key: Term,
    heap: &mut H,
    value: Option<&mut Option<Term>>,
) -> Option<Term> {
    let n = raw::map_size(map);
    if n == 0 {
        return None;
    }
    // Removing the last key leaves the empty map, the global literal: nothing is built.
    let left = n - 1;
    let need_words = if n == 1 {
        0
    } else {
        n + FLATMAP_HEADER_WORDS + left
    };
    let (output, start, [view]) = raw::produce_with_flatmaps(heap, need_words, [map]);
    let (ks, vs) = view.terms();
    if n == 1 {
        let found = if key.is_immed() {
            ks[0] == key
        } else {
            exact_eq(ks[0], key)
        };
        return found.then(|| {
            if let Some(output) = value {
                *output = Some(vs[0]);
            }
            erts_empty_map()
        });
    }
    // The key tuple (arity word, then keys) is followed by the map header and the values.
    let (tuple, rest) = output.split_at_mut(n);
    let (arity, keys) = tuple.split_at_mut(1);
    let (header, values) = rest.split_at_mut(FLATMAP_HEADER_WORDS);
    let found = if key.is_immed() {
        copy_until(key, [&ks[..left], &vs[..left]], [&mut *keys, &mut *values])
            .or_else(|| (ks[left] == key).then_some(left))
    } else {
        let found = key_position(ks, key);
        if let Some(at) = found {
            raw::copy_terms(&mut keys[..at], &ks[..at]);
            raw::copy_terms(&mut values[..at], &vs[..at]);
        }
        found
    };
    let Some(found) = found else {
        heap.hrelease(start.wrapping_add(need_words), start);
        return None;
    };
    if let Some(output) = value {
        *output = Some(vs[found]);
    }
    copy_pairs(
        [&ks[found + 1..], &vs[found + 1..]],
        [&mut keys[found..], &mut values[found..]],
    );
    arity[0].write((left as u64) << 6);
    header[0].write(MAP_HEADER_FLATMAP);
    header[1].write(left as u64);
    header[2].write(boxed(start).tagged_word());
    // The map header follows the key tuple inside the allocated block.
    Some(boxed(start.wrapping_add(n)))
}

/// The merge of two children if it needs no walk: the same subtree, or two leaves of one key.
/// Returns it with the mark of a node that has unique content (`HashmapMergeFrame::mix`).
// Port of erts/emulator/beam/erl_map.c:1622-1652 (hashmap_merge), OTP-29.1.1.
#[inline(always)]
pub(crate) fn merge_children(a: Term, b: Term, size: &mut usize) -> Option<(Term, i32)> {
    if a == b {
        *size -= if HashMapNode::leaf(b).is_some() {
            1
        } else {
            hashmap_subtree_size(b)
        };
        return Some((a, 0));
    }
    let (leaf_a, leaf_b) = (HashMapNode::leaf(a)?, HashMapNode::leaf(b)?);
    // Assume the values differ to avoid comparing possibly large subterms.
    exact_eq(leaf_a.head(), leaf_b.head()).then(|| {
        *size -= 1;
        (b, 2)
    })
}

// Port of erts/emulator/beam/erl_map.c:1608-1702 (hashmap_merge, recurse), OTP-29.1.1.
#[inline(always)]
fn open_children(
    sp: &mut HashmapMergeFrame,
    ctx: &HashmapMergeContext,
    coll_sz_a: &mut usize,
    coll_sz_b: &mut usize,
) {
    let level = ctx.lvl as usize;
    let [node_a, node_b] = sp.nodes;
    sp.abm = open_children_of(node_a, &mut sp.src_a, coll_sz_a, level);
    sp.bbm = open_children_of(node_b, &mut sp.src_b, coll_sz_b, level);
}

/// Put the cursor on the first child of `node` and return the bitmap of the children. A leaf is
/// a node with itself as the only child. Colliding leaves have a number instead of a bitmap.
#[inline(always)]
fn open_children_of(node: Term, src: &mut HamtCursor, colliding: &mut usize, level: usize) -> u32 {
    const HEAD_ARRAY_SUBTAG: u64 = MAP | (HEAD_ARRAY << 6);
    const HEAD_BITMAP_SUBTAG: u64 = MAP | (HEAD_BITMAP << 6);
    const NODE_BITMAP_SUBTAG: u64 = MAP | (NODE_BITMAP << 6);

    if let Some(leaf) = HashMapNode::leaf(node) {
        if level < HAMT_MAX_LEVEL {
            let hash = arinsal_term::internal_hash(leaf.head()) >> (4 * level);
            return 1 << (hash & 0xf);
        }
        *colliding = 1;
        return 0;
    }
    let header = src.open_node(node);
    match header.map_subtag() {
        HEAD_ARRAY_SUBTAG => {
            src.advance();
            0xffff
        }
        HEAD_BITMAP_SUBTAG => {
            src.advance();
            u32::from(header.hamt_bitmap())
        }
        NODE_BITMAP_SUBTAG => u32::from(header.hamt_bitmap()),
        _ => {
            debug_assert_eq!(level, HAMT_MAX_LEVEL);
            debug_assert_eq!(header.thing_subtag(), 0);
            *colliding = header.arityval();
            0
        }
    }
}

/// Walk both HAMTs until done or out of reductions, leaving the live PSTACK in `stack`.
// Port of erts/emulator/beam/erl_map.c:1558-1804 (hashmap_merge), OTP-29.1.1.
#[inline(always)]
pub(crate) fn hashmap_merge_walk<H: HeapAlloc + ?Sized>(
    [map_a, map_b]: [Term; 2],
    swap_args: bool,
    ctx: &mut HashmapMergeContext,
    reds: &mut isize,
    stack: &mut HashmapMergePStack<'_>,
    heap: &mut H,
) -> Option<Term> {
    let root_a = map_a;
    let root_b = map_b;
    let (mut coll_sz_a, mut coll_sz_b) = (0, 0);
    let mut loop_reds = *reds;
    let result = 'walk: {
        let mut sp = if stack.restore(&mut ctx.pstack) {
            top_frame(stack)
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
            ctx.size = map_size(map_a) + map_size(map_b);
            ctx.lvl = 0;
            if let Some((res, _)) = merge_children(map_a, map_b, &mut ctx.size) {
                break 'walk Some(res);
            }
            open_children(sp, ctx, &mut coll_sz_a, &mut coll_sz_b);
            sp.start_children(ctx.lvl as usize, heap);
            loop_reds -= 1;
            if loop_reds <= 0 {
                break 'walk None;
            }
            sp
        };

        loop {
            // resume_from_trap: both bitmaps are open and the next step is a child scan.
            let mut res = 'scan: {
                match sp.scan_children(ctx.lvl as usize, &mut ctx.size, &mut loop_reds, heap) {
                    Scan::Complete => {}
                    Scan::Merge => {
                        let [src_a, src_b] = sp.sources();
                        ctx.lvl += 1;
                        sp = stack.push(HashmapMergeFrame::new(src_a, src_b));
                        open_children(sp, ctx, &mut coll_sz_a, &mut coll_sz_b);
                        break 'scan Term::NON_VALUE;
                    }
                    Scan::Yield => break 'walk None,
                }
                match sp.mix {
                    0 | 1 => sp.nodes[0],
                    2 => sp.nodes[1],
                    3 => sp.finish_node(ctx.lvl as usize, ctx.size),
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
                    stack.pop();
                    sp = top_frame(stack);
                    sp.append_child(res, child_mix, ctx.lvl as usize, heap);
                    if sp.rbm != 0 {
                        sp.advance_sources();
                    }
                } else if (ctx.lvl as usize) < HAMT_MAX_LEVEL {
                    sp.start_children(ctx.lvl as usize, heap);
                    debug_assert_ne!(sp.rbm, 0);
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
        debug_assert_eq!(map_size(res), ctx.size);
        debug_assert_eq!(hashmap_subtree_size(res), ctx.size);
    } else {
        debug_assert!(coll_sz_a == 0 && coll_sz_b == 0);
    }
    result
}
