//! Port of erts/emulator/beam/erl_map.c (hxnode_t bulk construction arrays), OTP-29.1.1.

use super::{Cons, WrongShape, boxed_header, boxed_word, boxed_words_at};
use crate::hamt_sort::max_buckets;
use crate::stack::WStack;
use crate::{
    ARITY, Header, HeapAlloc, HxNode, MAP, MAP_HEADER_TAG_FLATMAP_HEAD,
    MAP_HEADER_TAG_HAMT_HEAD_ARRAY, MAP_HEADER_TAG_HAMT_NODE_BITMAP, Term,
    hashmap_from_unsorted_array_with_random, hashmap_key_hash,
};
use arinsal_alloc::typed::{AllocBlock, ErtsAlcType};
use std::ops::{Deref, DerefMut, Range};
use std::{marker::PhantomData, mem::MaybeUninit};

// Port of erts/emulator/beam/erl_map.c (hashmap_from_chunked_array), OTP-29.1.1.
#[inline(always)]
pub(crate) fn hxnode(nodes: &[HxNode], index: usize) -> &HxNode {
    // SAFETY: the chunked builder reads the records in turn, and the next one only for nodes
    // before the last.
    unsafe { nodes.get_unchecked(index) }
}

/// A boxed HAMT node. Heads carry the map size, bitmap nodes pack their occupied slots,
/// and collision tuples have only leaf slots. Each leaf is a `Cons` with key and value.
// Port of erts/emulator/beam/erl_map.h (HAMT_SUBTAG_*, MAP_HEADER_VAL), OTP-29.1.1.
#[derive(Clone, Copy)]
pub struct HashMapNode<'h> {
    term: Term,
    first: usize,
    len: usize,
    heap: PhantomData<&'h ()>,
}

impl TryFrom<Term> for HashMapNode<'_> {
    type Error = WrongShape;

    #[inline(always)]
    fn try_from(term: Term) -> Result<Self, WrongShape> {
        let header = Header::from_bits(boxed_header(term).ok_or(WrongShape)?);
        match header.thing_subtag() {
            MAP if header.map_kind() != MAP_HEADER_TAG_FLATMAP_HEAD => {}
            ARITY if header.arityval() >= 2 => {}
            _ => return Err(WrongShape),
        }
        Ok(Self::from_header(term, header))
    }
}

impl<'h> HashMapNode<'h> {
    /// Interpret a header already selected as a HAMT head, bitmap node or collision tuple.
    #[inline(always)]
    pub(crate) fn from_header(term: Term, header: Header) -> Self {
        debug_assert_eq!(term.bits() & 3, 2);
        let (first, len) = if header.thing_subtag() == ARITY {
            (1, header.arityval())
        } else {
            debug_assert_eq!(header.thing_subtag(), MAP);
            debug_assert_ne!(header.map_kind(), MAP_HEADER_TAG_FLATMAP_HEAD);
            let first = if header.map_kind() == MAP_HEADER_TAG_HAMT_NODE_BITMAP {
                1
            } else {
                2
            };
            (first, hashmap_child_count(header))
        };
        Self {
            term,
            first,
            len,
            heap: PhantomData,
        }
    }

    /// Whether this node stores a map size.
    #[inline(always)]
    pub fn is_head(&self) -> bool {
        self.first == 2
    }

    /// The map size from a head node (`hashmap_size`).
    #[inline(always)]
    pub fn map_size(&self) -> Option<usize> {
        self.is_head()
            .then(|| usize::try_from(boxed_word(self.term, 1)).expect("map head size is Uint"))
    }

    /// Interpret a HAMT child if it is a leaf (`is_list` then `list_val`).
    #[inline(always)]
    pub fn leaf(term: Term) -> Option<Cons<'h>> {
        Cons::list_val(term)
    }

    /// Terms in the packed child slots, in heap order.
    #[inline(always)]
    pub fn children(&self) -> impl DoubleEndedIterator<Item = Term> + ExactSizeIterator + '_ {
        self.words().iter().copied().map(Term)
    }

    #[inline(always)]
    pub(super) fn words(&self) -> &[u64] {
        boxed_words_at(self.term, self.first, self.len)
    }

    #[inline(always)]
    pub(crate) fn child_range(&self) -> std::ops::Range<usize> {
        self.first..self.first + self.len
    }
}

// Port of erts/emulator/beam/erl_map.c (hashmap_iterator_next) and erl_map.h
// (HAMT_HEAD_ARRAY_SZ, hashmap_bitcount), OTP-29.1.1.
#[inline(always)]
fn hashmap_child_count(header: Header) -> usize {
    if header.map_kind() == MAP_HEADER_TAG_HAMT_HEAD_ARRAY {
        16
    } else {
        header.hamt_bitmap().count_ones() as usize
    }
}

/// Total words of a live boxed object, including its header.
///
/// # Safety
/// `ptr` must address the complete initialized object described by `header`.
// Port of erts/emulator/beam/erl_gc.h (move_boxed), OTP-29.1.1.
#[inline(always)]
pub unsafe fn boxed_object_words(header: Header, ptr: *const u64) -> usize {
    let mut payload = header.header_arity();
    match header.thing_subtag() {
        MAP => {
            if header.map_kind() == MAP_HEADER_TAG_FLATMAP_HEAD {
                let size = ptr.wrapping_add(1).cast::<usize>();
                // SAFETY: word 1 of the live flatmap is its initialized Uint size.
                payload += unsafe { size.read() } + 1;
            } else {
                payload += hashmap_child_count(header);
            }
        }
        crate::FUN => payload += header.fun_num_free(),
        _ => {}
    }
    1 + payload
}

/// Range of tagged term words in a boxed object.
///
/// # Safety
/// `ptr` must address the complete initialized object described by `header`.
// Port of the field layout used in erts/emulator/beam/erl_gc.c (do_minor), OTP-29.1.1.
pub(crate) unsafe fn boxed_term_range(header: Header, ptr: *const u64) -> std::ops::Range<usize> {
    // SAFETY: The caller provides a live, initialized boxed object.
    let words = unsafe { boxed_object_words(header, ptr) };
    match header.thing_subtag() {
        crate::ARITY | crate::RECORD => 1..words,
        MAP => crate::hamt::child_range(header, words),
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

/// Reserve map heap words before they are initialized.
// Port of erts/emulator/beam/erl_map.c (erts_hashmap_from_ks_and_vs_extra), OTP-29.1.1.
pub(crate) fn produce_heap<H: HeapAlloc + ?Sized>(
    heap: &mut H,
    words: usize,
    extra: usize,
) -> (&mut [MaybeUninit<u64>], *mut u64) {
    let ptr = heap.alloc_halloc_with_extra(words, extra);
    // SAFETY: HAlloc reserves exclusive, word-aligned storage. The heap stays borrowed while
    // the slice is used and its slots may be uninitialized.
    let slots = unsafe { std::slice::from_raw_parts_mut(ptr.cast::<MaybeUninit<u64>>(), words) };
    (slots, ptr)
}

// Port of erts/emulator/beam/erl_map.c:2337-2344 (hashmap_iterator_init), OTP-29.1.1.
#[inline]
pub(crate) fn hashmap_iterator_init(stack: &mut WStack<u64, 16>, node: Term) {
    stack.push_words([Term::NON_VALUE.bits(), 0, node.bits()]);
}

// Port of erts/emulator/beam/erl_map.c:2346-2376 (hashmap_iterator_next), OTP-29.1.1.
pub(crate) fn hashmap_iterator_next(stack: &mut WStack<u64, 16>) -> Term {
    loop {
        let mut node = Term(stack.pop().expect("hashmap iterator node"));
        if node.is_non_value() {
            return node;
        }
        let index = stack.pop().expect("hashmap iterator index");
        let mut index = usize::try_from(index).expect("hashmap iterator index is Uint");
        loop {
            let header = Header::from_bits(boxed_word(node, 0));
            let view = HashMapNode::from_header(node, header);
            let Some(&child) = view.words().get(index) else {
                break;
            };
            let child = Term(child);
            index += 1;
            stack.push_words([index as u64, node.bits()]);
            if child.bits() & 3 == 1 {
                return child;
            }
            node = child;
            index = 0;
        }
    }
}

/// `ErtsDynamicWStack` of a map iterator that a NIF holds: `hashmap_iterator_init`,
/// `hashmap_iterator_next` and `hashmap_iterator_prev` on a stack of its own.
pub struct HashMapIterator {
    stack: WStack<u64, 16>,
}

impl HashMapIterator {
    /// `WSTACK_INIT(wstack, ERTS_ALC_T_NIF)`: an empty stack, to be started by [`Self::init`].
    pub fn new() -> Self {
        Self {
            stack: WStack::with_allocator(ErtsAlcType::NIF),
        }
    }

    /// Start before the first pair of the hashmap `map`, or after its last one (`reverse`).
    // Port of erts/emulator/beam/erl_map.c:2337-2344 (hashmap_iterator_init), OTP-29.1.1.
    pub fn init(&mut self, map: Term, reverse: bool) {
        let index = if reverse {
            HashMapNode::from_header(map, Header::from_bits(boxed_word(map, 0))).len + 1
        } else {
            0
        };
        self.stack
            .push_words([Term::NON_VALUE.bits(), index as u64, map.bits()]);
    }

    /// The next leaf, `None` after the last one.
    pub fn next_leaf(&mut self) -> Option<Term> {
        let leaf = hashmap_iterator_next(&mut self.stack);
        (!leaf.is_non_value()).then_some(leaf)
    }

    /// The previous leaf, `None` before the first one.
    // Port of erts/emulator/beam/erl_map.c:2383-2420 (hashmap_iterator_prev), OTP-29.1.1.
    pub fn prev_leaf(&mut self) -> Option<Term> {
        loop {
            let mut node = Term(self.stack.pop().expect("hashmap iterator node"));
            if node.is_non_value() {
                return None;
            }
            let index = self.stack.pop().expect("hashmap iterator index");
            let mut index = usize::try_from(index).expect("hashmap iterator index is Uint");
            loop {
                let header = Header::from_bits(boxed_word(node, 0));
                let view = HashMapNode::from_header(node, header);
                let words = view.words();
                index = index.min(words.len() + 1) - 1;
                if index == 0 {
                    break;
                }
                let child = Term(words[index - 1]);
                self.stack.push_words([index as u64, node.bits()]);
                if child.bits() & 3 == 1 {
                    return Some(child);
                }
                node = child;
                index = usize::MAX;
            }
        }
    }
}

impl Default for HashMapIterator {
    fn default() -> Self {
        Self::new()
    }
}

/// Count the leaves under a live boxed HAMT node.
// Port of erts/emulator/beam/erl_map.c (hashmap_subtree_size), OTP-29.1.1.
pub fn hashmap_subtree_size(node: Term) -> usize {
    let mut stack = WStack::new();
    hashmap_iterator_init(&mut stack, node);
    let mut size = 0;
    while !hashmap_iterator_next(&mut stack).is_non_value() {
        size += 1;
    }
    size
}

/// Build a hashmap from leaf conses already committed to the caller's heap.
///
/// # Safety
/// The nonempty leaf array must stay live and stable for the lifetime of the resulting map.
// Port of erts/emulator/beam/erl_map.c:644-668 (erts_hashmap_from_array), OTP-29.1.1.
pub unsafe fn hashmap_from_array<H: HeapAlloc + ?Sized>(
    leaves: &[[Term; 2]],
    reject_dupkeys: bool,
    heap: &mut H,
    random: &mut impl FnMut() -> u32,
) -> Option<Term> {
    let mut hxns = HxNodeArray::new(leaves.len(), ErtsAlcType::TMP);
    for leaf in leaves {
        hxns.push(HxNode {
            hx: hashmap_key_hash(leaf[0]),
            val: Term::from_ptr(leaf.as_ptr().cast::<u64>().cast_mut(), 1),
        });
    }
    hashmap_from_unsorted_array_with_random(&mut hxns, reject_dupkeys, heap, random)
}

/// Owns the `hxnode_t` array until map construction or its continuation finishes.
///
/// The block has room for the records twice and for the counters of [`crate::hamt_sort`]: the
/// records are filled into the first half and placed in order into the second. With half the
/// words of an erts record both halves take the 32 bytes that erts allocates for each entry.
pub struct HxNodeArray {
    block: AllocBlock,
    /// Records in each half.
    size: usize,
    len: usize,
    /// The records are in the second half.
    placed: bool,
}

impl HxNodeArray {
    const WORDS_PER_NODE: usize = {
        assert!(align_of::<HxNode>() == align_of::<u64>());
        assert!(size_of::<HxNode>() == 2 * size_of::<u64>());
        2
    };

    /// `erts_alloc(type, n * sizeof(hxnode_t))`. Yielding callers pass `MAP_TRAP`,
    /// while synchronous callers can use the allocating scheduler's `TMP` allocator.
    // Port of erts/emulator/beam/erl_map.c:511,739 (hxnode_t allocation), OTP-29.1.1.
    pub fn new(size: usize, allocation_type: ErtsAlcType) -> Self {
        let words = size
            .checked_mul(2 * Self::WORDS_PER_NODE)
            .and_then(|words| words.checked_add(max_buckets(size)))
            .expect("hxnode array size fits");
        Self {
            block: AllocBlock::new(allocation_type, words),
            size,
            len: 0,
            placed: false,
        }
    }

    /// Initialize the next record in the leaf loop.
    #[inline(always)]
    pub fn push(&mut self, node: HxNode) {
        debug_assert!(!self.placed);
        assert!(self.len < self.size);
        let slot = self.len;
        self.words().as_chunks_mut().0[slot] =
            [MaybeUninit::new(node.hx), MaybeUninit::new(node.val.bits())];
        self.len += 1;
    }

    /// Restrict the active range to the compacted prefix, keeping the original allocation.
    pub(crate) fn truncate(&mut self, size: usize) {
        debug_assert!(size <= self.len);
        self.len = size;
    }

    /// All words of the block.
    #[inline(always)]
    fn words(&mut self) -> &mut [MaybeUninit<u64>] {
        let words = self.block.as_mut_ptr().cast::<MaybeUninit<u64>>();
        // SAFETY: the block is exclusively owned and its words need no value as MaybeUninit.
        unsafe { std::slice::from_raw_parts_mut(words, self.block.len()) }
    }

    /// The words of the two halves, by records, and the counters.
    #[inline(always)]
    fn parts(&mut self) -> (&mut [NodeWords], &mut [NodeWords], &mut [MaybeUninit<u64>]) {
        let size = self.size;
        let (nodes, counts) = self.words().split_at_mut(2 * Self::WORDS_PER_NODE * size);
        let (first, second) = nodes.as_chunks_mut().0.split_at_mut(size);
        (first, second, counts)
    }

    /// Set the first `buckets` counters to zero.
    pub(crate) fn clear_counts(&mut self, buckets: usize) {
        self.parts().2[..buckets].fill(MaybeUninit::new(0));
    }

    /// Count the records `range` by the bucket of their hash, and join their hashes in `seen` by
    /// "and" and by "or".
    pub(crate) fn count(
        &mut self,
        range: Range<usize>,
        shift: u32,
        buckets: usize,
        seen: &mut (u64, u64),
    ) {
        let placed = self.placed;
        let (first, second, counts) = self.parts();
        let nodes = if placed { second } else { first };
        let counts = live(&mut counts[..buckets]);
        let (mut and, mut or) = *seen;
        for [hx, _] in live(nodes[range].as_flattened_mut()).as_chunks().0 {
            and &= hx;
            or |= hx;
            counts[bucket(*hx, shift, buckets)] += 1;
        }
        *seen = (and, or);
    }

    /// Turn each count into the place of the first record of its bucket. The buckets lie one
    /// after the other from `start`; `each` gets the range of every one.
    pub(crate) fn counts_to_starts(
        &mut self,
        buckets: usize,
        start: usize,
        mut each: impl FnMut(Range<usize>),
    ) {
        let mut start = start as u64;
        for count in live(&mut self.parts().2[..buckets]) {
            let end = start + *count;
            *count = start;
            each(index(start)..index(end));
            start = end;
        }
    }

    /// Copy the records `range` of the first half into their buckets in the second.
    pub(crate) fn place(&mut self, range: Range<usize>, shift: u32, buckets: usize) {
        let (first, second, counts) = self.parts();
        let counts = live(&mut counts[..buckets]);
        for node in live(first[range].as_flattened_mut()).as_chunks::<2>().0 {
            let place = &mut counts[bucket(node[0], shift, buckets)];
            second[index(*place)] = node.map(MaybeUninit::new);
            *place += 1;
        }
    }

    /// All records are in the second half now.
    pub(crate) fn use_placed(&mut self) {
        self.placed = true;
    }

    /// Copy the records `range` of the second half back into the first, to place them again.
    pub(crate) fn copy_back(&mut self, range: Range<usize>) {
        let (first, second, _) = self.parts();
        first[range.clone()].copy_from_slice(&second[range]);
    }
}

/// The hash and the leaf of a record, as words of the block.
type NodeWords = [MaybeUninit<u64>; HxNodeArray::WORDS_PER_NODE];

/// Words of the block that have been written: records below `len` in a half that was filled,
/// counters after `clear_counts`.
#[inline(always)]
fn live(words: &mut [MaybeUninit<u64>]) -> &mut [u64] {
    // SAFETY: only this module calls it, for the words named above.
    unsafe { words.assume_init_mut() }
}

#[inline(always)]
fn index(place: u64) -> usize {
    usize::try_from(place).expect("a place in the array")
}

/// The bucket of a hash whose bits from `shift` up are looked at, the highest hash first.
#[inline(always)]
fn bucket(hx: u64, shift: u32, buckets: usize) -> usize {
    index(!hx >> shift) & (buckets - 1)
}

impl Deref for HxNodeArray {
    type Target = [HxNode];

    #[inline(always)]
    fn deref(&self) -> &Self::Target {
        let start = if self.placed { self.size } else { 0 };
        let nodes = self.block.as_ptr().cast::<HxNode>().wrapping_add(start);
        // SAFETY: `len` covers only initialized records in the half that is in use.
        unsafe { std::slice::from_raw_parts(nodes, self.len) }
    }
}

impl DerefMut for HxNodeArray {
    #[inline(always)]
    fn deref_mut(&mut self) -> &mut Self::Target {
        let start = if self.placed { self.size } else { 0 };
        let nodes = self.block.as_mut_ptr().cast::<HxNode>();
        let nodes = nodes.wrapping_add(start);
        // SAFETY: `len` covers initialized records and the borrow is exclusive.
        unsafe { std::slice::from_raw_parts_mut(nodes, self.len) }
    }
}
