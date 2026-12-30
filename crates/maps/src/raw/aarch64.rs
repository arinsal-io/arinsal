//! The loops of this crate that have a version of their own for aarch64. Those of the other
//! processors stay as they are: what is faster here can be slower there (docs/runtime/arm-loops.md).

use super::hashmap_merge::HamtCursor;
use super::map_next::{
    HAMT_MAX_LEVEL, Level, MAP_SMALL_MAP_LIMIT, PATH_ELEM_SIZE, PATH_ELEMS_PER_DIGIT, entered,
    hashmap_node_children, path_integer, regrow_collision_block,
};
use super::{boxed, produce, read_word, write_words};
use crate::POS_BIG_SUBTAG;
use crate::aarch64::merge_children;
use arinsal_term::raw::term_from_bits;
use arinsal_term::{Header, HeapAlloc, Term};
use std::mem::MaybeUninit;

/// Hashmap step for `erts_internal:map_next/3` that adds `{K, V}` to a list.
///
/// The children are walked from the last to the first, so that the list has them in order. A
/// level is a pointer behind its next child, as in `map_next_hamt_iter`
/// (docs/runtime/map-walks.md).
///
/// # Safety
/// `mp` is the head of the live HAMT `map`.
// Port of erts/emulator/beam/erl_map.c:3739-4134 (erts_internal_map_next_3), OTP-29.1.1.
#[inline(always)]
pub(super) unsafe fn map_next_hamt_list<H: HeapAlloc + ?Sized>(
    heap: &mut H,
    fcalls: &mut i32,
    path: Term,
    map: Term,
    mp: *const u64,
    acc: Term,
) -> Option<Term> {
    let budget = (*fcalls / 4).max(1);
    let mut elems = i32::try_from((budget as u64).min(read_word(mp, 1))).unwrap();

    let mut curr_path: u64;
    let mut path_rest: &[u64] = &[];
    let path_bits = path.tagged_word();
    if path_bits & 0xf == 0xf {
        curr_path = path_bits >> 4;
        if curr_path == 0 {
            elems = elems.min(MAP_SMALL_MAP_LIMIT);
        }
    } else if path_bits & 3 == 2 {
        let big = (path_bits - 2) as *const u64;
        let hdr = Header::from_bits(read_word(big, 0));
        if hdr.thing_subtag() != POS_BIG_SUBTAG {
            return None;
        }
        curr_path = read_word(big, 1);
        // SAFETY: the live bignum has arityval digits after its header.
        path_rest = unsafe { std::slice::from_raw_parts(big.wrapping_add(2), hdr.arityval() - 1) };
    } else {
        return None;
    }

    // First look for the starting leaf using `path`, entering its ancestors on the way.
    let mut levels = [const { MaybeUninit::<Level>::uninit() }; HAMT_MAX_LEVEL];
    let mut depth = 0;
    let (mut first, mut sz, mut colliders) = hashmap_node_children(map.tagged_word());
    let (mut ptr, mut end);
    let mut i = 1;
    loop {
        // The path of a list counts from the last child.
        let from_end = usize::try_from(curr_path & 0xf).unwrap();
        if from_end >= sz {
            return None;
        }
        end = first.wrapping_add(sz);
        ptr = end.wrapping_sub(from_end);
        let child = read_word(ptr.wrapping_sub(1), 0);
        if child & 2 == 0 {
            break;
        }
        levels[depth].write((ptr.wrapping_sub(1), end, first));
        depth += 1;
        (first, sz, colliders) = hashmap_node_children(child);
        curr_path >>= PATH_ELEM_SIZE;
        if i == PATH_ELEMS_PER_DIGIT {
            i = 0;
            (curr_path, path_rest) = path_rest
                .split_first()
                .map_or((0, path_rest), |(digit, rest)| (*digit, rest));
        }
        i += 1;
    }

    let orig_elems = elems;
    if colliders && ptr == end {
        elems = elems.max(i32::try_from(sz).unwrap());
    }
    let words = 5 * usize::try_from(elems).unwrap();
    let mut hp = heap.alloc_halloc(words);
    let mut hp_end = hp.wrapping_add(words);
    let mut res = acc.tagged_word();

    // Walk the HAMT until the block is full.
    'walk: loop {
        while ptr != first {
            if hp == hp_end {
                break 'walk;
            }
            ptr = ptr.wrapping_sub(1);
            let child = read_word(ptr, 0);
            if child & 2 == 0 {
                let leaf = (child - 1) as *const u64;
                let pair = [
                    2 << 6,
                    read_word(leaf, 0),
                    read_word(leaf, 1),
                    hp as u64 + 2,
                    res,
                ];
                write_words(hp, pair);
                res = hp as u64 + 3 * 8 + 1;
                hp = hp.wrapping_add(5);
                continue;
            }
            levels[depth].write((ptr, end, first));
            depth += 1;
            (first, sz, colliders) = hashmap_node_children(child);
            end = first.wrapping_add(sz);
            ptr = end;
            if colliders && hp.wrapping_add(5 * sz) > hp_end {
                // A node of equal hashes is never cut.
                (hp, hp_end) = regrow_collision_block(heap, hp_end, hp, 5 * sz);
            }
        }
        if depth == 0 {
            break;
        }
        depth -= 1;
        (ptr, end, first) = entered(&levels, depth);
    }
    let left = (hp_end as usize - hp as usize) / (5 * size_of::<u64>());
    *fcalls -= 4 * (orig_elems - i32::try_from(left).unwrap());

    // The walk stops before a leaf that has no room, or behind the first child of the root.
    if ptr == first {
        heap.hrelease(hp_end, hp);
        return Some(term_from_bits(res));
    }
    // The path of the next leaf, one digit of four bits for each level.
    let digit = |level: usize| {
        if level == depth {
            (end as usize - ptr as usize) / size_of::<u64>()
        } else {
            let (child, end, _) = entered(&levels, level);
            (end as usize - child as usize) / size_of::<u64>() - 1
        }
    };
    let next_path = (0..=depth).rev().fold(0, |path, level| {
        path << PATH_ELEM_SIZE | digit(level) as u64
    });
    let path_term = path_integer(heap, next_path);
    // The two cons cells of [Path, Map | Pairs].
    let (words, cells) = produce(heap, 4);
    words.write_copy_of_slice(&[map.tagged_word(), res, path_term, cells as u64 + 1]);
    Some(term_from_bits(cells as u64 + 2 * 8 + 1))
}

/// A cursor on the first child of a new node on the process heap, or null.
#[derive(Clone, Copy)]
struct NodeSlots(HamtCursor);

impl NodeSlots {
    /// Reserve a node for the children of `bitmap` and write its header.
    // Port of erts/emulator/beam/erl_map.c:1779-1794 (hashmap_merge), OTP-29.1.1.
    #[inline(always)]
    fn alloc<H: HeapAlloc + ?Sized>(level: usize, bitmap: u32, heap: &mut H) -> Self {
        use crate::merge::{HALLOC_EXTRA, HEAD_ARRAY, HEAD_BITMAP, NODE_BITMAP};

        let count = bitmap.count_ones() as usize;
        #[expect(
            clippy::cast_possible_truncation,
            reason = "erl_map.h MAKE_MAP_HEADER casts the Uint32 abm | bbm union to Uint16"
        )]
        let bitmap = bitmap as u16;
        let (node_type, head) = match (level, count) {
            (0, 16) => (HEAD_ARRAY, 2),
            (0, _) => (HEAD_BITMAP, 2),
            _ => (NODE_BITMAP, 1),
        };
        let node = heap.halloc_with_extra(head + count, HALLOC_EXTRA);
        let (words, node) = node.into_words();
        words[0].write(crate::header(node_type, bitmap));
        Self(HamtCursor {
            at: node.wrapping_add(head).cast(),
        })
    }

    /// Write the child `at`, which is less than the number of children that `alloc` was given.
    #[inline(always)]
    fn write(self, at: usize, child: Term) {
        self.write_word(self.0.at.wrapping_add(at), child.tagged_word());
    }

    #[inline(always)]
    fn write_word(self, slot: *const Term, word: u64) {
        write_words(slot.cast_mut().cast(), [word]);
    }

    /// The node, whose children are written. The head has the size of the map before them.
    #[inline(always)]
    fn finish(self, level: usize, size: usize) -> Term {
        let mut start = self.0.at.wrapping_sub(1);
        if level == 0 {
            self.write_word(start, size as u64);
            start = start.wrapping_sub(1);
        }
        boxed(start.cast_mut().cast())
    }
}

/// Why a scan of children ended.
pub(crate) enum Scan {
    /// There are no more.
    Complete,
    /// The next two have to be merged.
    Merge,
    /// The reductions are used up.
    Yield,
}

/// One level of the parallel HAMT walk, initialized in the order of the merge labels.
// Port of erts/emulator/beam/erl_map.c:1467-1476 (HashmapMergePStackType), OTP-29.1.1.
#[derive(Clone, Copy)]
#[repr(C)]
pub(crate) struct HashmapMergeFrame {
    /// The input nodes.
    pub(crate) nodes: [Term; 2],
    pub(crate) src_a: HamtCursor,
    pub(crate) src_b: HamtCursor,
    pub(crate) abm: u32,
    pub(crate) bbm: u32,
    /// The children that the merge has yet to visit.
    pub(crate) rbm: u32,
    /// `&1`: unique A content in this node, `&2`: unique B content.
    pub(crate) mix: i32,
    /// The number of children that the result has so far.
    ix: u32,
    /// Those of them, by their places, where the inputs have equal nodes that are not the same.
    /// Kept as long as there is no new node.
    equal: u32,
    /// The new node once there is one: while `mix` is 3.
    node: NodeSlots,
}

impl HashmapMergeFrame {
    /// Both cursors, one word at a time. `advance_sources` stores them as two words; joined into
    /// one vector load they would have to wait for these stores to leave the store buffer.
    #[inline(always)]
    pub(crate) fn sources(&self) -> [HamtCursor; 2] {
        [&self.src_a, &self.src_b].map(HamtCursor::load)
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

    /// A frame for the two nodes under the cursors, whose children are not open yet.
    #[inline(always)]
    pub(crate) fn new(src_a: HamtCursor, src_b: HamtCursor) -> Self {
        Self {
            nodes: [src_a.current(), src_b.current()],
            src_a,
            src_b,
            abm: 0,
            bbm: 0,
            rbm: 0,
            mix: 0,
            ix: 0,
            equal: 0,
            node: NodeSlots(HamtCursor {
                at: std::ptr::null(),
            }),
        }
    }

    /// Start building the output node from the union of its input bitmaps, which also tell
    /// whether there are children that only one of the nodes has.
    #[inline(always)]
    pub(crate) fn start_children<H: HeapAlloc + ?Sized>(&mut self, level: usize, heap: &mut H) {
        let (abm, bbm) = (self.abm, self.bbm);
        self.rbm = abm | bbm;
        self.mix = i32::from(abm & !bbm != 0) | i32::from(bbm & !abm != 0) << 1;
        if self.mix == 3 {
            self.node = NodeSlots::alloc(level, abm | bbm, heap);
        }
    }

    /// Make the node when its next child is the first that keeps it from being one of its
    /// inputs. The `ix` children before that are those of the input that `mix` names, behind
    /// whose cursor they lie (docs/runtime/arm-loops.md). Of two equal nodes the result has that
    /// of A, as in erts.
    #[inline(always)]
    fn split<H: HeapAlloc + ?Sized>(
        &self,
        mix: i32,
        [src_a, src_b]: [HamtCursor; 2],
        ix: usize,
        level: usize,
        heap: &mut H,
    ) -> NodeSlots {
        let node = NodeSlots::alloc(level, self.abm | self.bbm, heap);
        let mut src = if mix == 2 { src_b } else { src_a };
        src.at = src.at.wrapping_sub(ix);
        for at in 0..ix {
            node.write(at, src.next());
        }
        if mix == 2 && self.equal != 0 {
            self.take_equal_nodes(node, src_a, ix);
        }
        node
    }

    /// Write the nodes of A at the places in `equal` over those of B. `src_a` has passed the
    /// children of A among the first `ix` of the result.
    #[cold]
    #[inline(never)]
    fn take_equal_nodes(&self, node: NodeSlots, src_a: HamtCursor, ix: usize) {
        let mut rest = self.abm | self.bbm;
        let places = std::array::from_fn::<_, 16, _>(|_| {
            let bit = rest.isolate_lowest_one();
            rest ^= bit;
            self.abm & bit != 0
        });
        let passed = places[..ix].iter().filter(|&&in_a| in_a).count();
        let mut src_a = HamtCursor {
            at: src_a.at.wrapping_sub(passed),
        };
        for (at, _) in places[..ix].iter().enumerate().filter(|(_, in_a)| **in_a) {
            let child = src_a.next();
            if self.equal >> at & 1 != 0 {
                node.write(at, child);
            }
        }
    }

    /// Take children up to the next two that have to be merged: those that only one of the
    /// nodes has, and those of both that [`merge_children`] settles, each of which costs a
    /// reduction like a recursive merge.
    ///
    /// The children of one node are copied in runs. Before there is a new node, those that only
    /// one has are its own in any result, and are passed over at once. The positions stay in
    /// registers until the scan ends.
    // Port of erts/emulator/beam/erl_map.c:1741-1776 (hashmap_merge), OTP-29.1.1.
    #[inline(always)]
    pub(crate) fn scan_children<H: HeapAlloc + ?Sized>(
        &mut self,
        level: usize,
        size: &mut usize,
        reds: &mut isize,
        heap: &mut H,
    ) -> Scan {
        let (abm, bbm) = (self.abm, self.bbm);
        let mut pending = self.rbm;
        let mut mix = self.mix;
        let mut ix = self.ix;
        let [mut src_a, mut src_b] = self.sources();
        let mut node = self.node;
        let lowest = u32::isolate_lowest_one;
        let scan = loop {
            if mix == 3 {
                let mut append = |child: Term| {
                    node.write(ix as usize, child);
                    ix += 1;
                };
                while lowest(pending) & abm & !bbm != 0 {
                    append(src_a.next());
                    pending &= pending - 1;
                }
                while lowest(pending) & bbm & !abm != 0 {
                    append(src_b.next());
                    pending &= pending - 1;
                }
                if pending == 0 {
                    break Scan::Complete;
                }
                if lowest(pending) & abm & bbm == 0 {
                    continue;
                }
            } else {
                if pending & abm & bbm == 0 {
                    break Scan::Complete;
                }
                while lowest(pending) & abm & bbm == 0 {
                    if mix == 2 {
                        src_b.advance();
                    } else {
                        src_a.advance();
                    }
                    ix += 1;
                    pending &= pending - 1;
                }
            }
            pending &= pending - 1;
            let Some((child, unique)) = merge_children(src_a.current(), src_b.current(), size)
            else {
                break Scan::Merge;
            };
            if mix != 3 && mix | unique == 3 {
                node = self.split(mix, [src_a, src_b], ix as usize, level, heap);
            }
            mix |= unique;
            if mix == 3 {
                node.write(ix as usize, child);
            }
            ix += 1;
            src_a.advance();
            src_b.advance();
            *reds -= 1;
            if *reds <= 0 {
                break Scan::Yield;
            }
        };
        self.rbm = pending;
        self.ix = ix;
        self.mix = mix;
        self.node = node;
        self.src_a = src_a;
        self.src_b = src_b;
        scan
    }

    /// Take the result of a recursive merge, and the mark of its content, as the next child. The
    /// cursors have not passed it yet.
    #[inline(always)]
    pub(crate) fn append_child<H: HeapAlloc + ?Sized>(
        &mut self,
        child: Term,
        unique: i32,
        level: usize,
        heap: &mut H,
    ) {
        let ix = self.ix as usize;
        if self.mix != 3 && self.mix | unique == 3 {
            self.node = self.split(self.mix, self.sources(), ix, level, heap);
        }
        self.mix |= unique;
        if self.mix == 3 {
            self.node.write(ix, child);
        } else {
            self.equal |= u32::from(unique == 0) << ix;
        }
        self.ix += 1;
    }

    /// The new node, when all children are in it.
    #[inline(always)]
    pub(crate) fn finish_node(&self, level: usize, size: usize) -> Term {
        self.node.finish(level, size)
    }
}
