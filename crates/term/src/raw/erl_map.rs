//! Port of erts/emulator/beam/erl_map.c (hxnode_t bulk construction arrays), OTP-29.1.1.

use super::{Cons, WrongShape, boxed_header, boxed_word, boxed_words_at};
use crate::stack::WStack;
use crate::{
    ARITY, Header, HeapAlloc, HxNode, MAP, MAP_HEADER_TAG_FLATMAP_HEAD,
    MAP_HEADER_TAG_HAMT_HEAD_ARRAY, MAP_HEADER_TAG_HAMT_NODE_BITMAP, Term,
    hashmap_from_unsorted_array_with_random, hashmap_key_hash,
};
use arinsal_alloc::typed::{AllocBlock, ErtsAlcType};
use std::ops::{Deref, DerefMut};
use std::{marker::PhantomData, mem::MaybeUninit};

// Port of erts/emulator/beam/erl_map.c (hashmap_from_chunked_array), OTP-29.1.1.
#[inline(always)]
pub(crate) fn hxnode(nodes: &[HxNode], index: usize) -> &HxNode {
    // SAFETY: the chunked builder follows skip counts between initialized runs. It reads
    // the next run only during iterations for nodes before the final run.
    unsafe { nodes.get_unchecked(index) }
}

// Port of erts/emulator/beam/erl_map.c (hxnodecmp), OTP-29.1.1.
pub(crate) fn node_cmp_hash(a: *const HxNode, b: *const HxNode) -> i32 {
    // SAFETY: qsort passes initialized records from its live HxNode array.
    let a_hx = unsafe { (*a).hx };
    // SAFETY: both qsort inputs are live for the comparison.
    let b_hx = unsafe { (*b).hx };
    if a_hx < b_hx {
        1
    } else if a_hx == b_hx {
        0
    } else {
        -1
    }
}

// Port of erts/emulator/beam/erl_map.c (hxnodecmpkey), OTP-29.1.1.
pub(crate) fn node_cmp_key(a: *const HxNode, b: *const HxNode) -> i32 {
    // SAFETY: qsort passes initialized leaf records from its live HxNode array.
    let a_val = unsafe { (*a).val };
    // SAFETY: both qsort inputs are live for the comparison.
    let b_val = unsafe { (*b).val };
    let comparison = crate::cmp_exact(crate::hamt::leaf_key(a_val), crate::hamt::leaf_key(b_val));
    match comparison.cmp(&0) {
        std::cmp::Ordering::Less => -1,
        std::cmp::Ordering::Equal => 0,
        std::cmp::Ordering::Greater => 1,
    }
}

// Port of erts/emulator/beam/utils.c (erts_qsort_swap), OTP-29.1.1.
#[inline(always)]
pub(crate) fn swap_nodes(left: *mut HxNode, right: *mut HxNode) {
    if left == right {
        return;
    }
    let left = left.cast::<u64>();
    let right = right.cast::<u64>();
    for word in 0..size_of::<HxNode>() / size_of::<u64>() {
        let left = left.wrapping_add(word);
        let right = right.wrapping_add(word);
        let value = super::load_at(right);
        super::store_at(right, super::load_at(left));
        super::store_at(left, value);
    }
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
    for (i, leaf) in leaves.iter().enumerate() {
        hxns.push(HxNode {
            hx: hashmap_key_hash(leaf[0]),
            val: Term::from_ptr(leaf.as_ptr().cast::<u64>().cast_mut(), 1),
            skip: 1,
            i,
        });
    }
    hashmap_from_unsorted_array_with_random(&mut hxns, reject_dupkeys, heap, random)
}

/// Owns the `hxnode_t` array until map construction or its continuation finishes.
pub struct HxNodeArray {
    block: AllocBlock,
    len: usize,
}

impl HxNodeArray {
    const WORDS_PER_NODE: usize = {
        assert!(align_of::<HxNode>() == align_of::<u64>());
        assert!(size_of::<HxNode>() == 4 * size_of::<u64>());
        4
    };

    /// `erts_alloc(type, n * sizeof(hxnode_t))`. Yielding callers pass `MAP_TRAP`,
    /// while synchronous callers can use the allocating scheduler's `TMP` allocator.
    // Port of erts/emulator/beam/erl_map.c:511,739 (hxnode_t allocation), OTP-29.1.1.
    pub fn new(size: usize, allocation_type: ErtsAlcType) -> Self {
        let words = size
            .checked_mul(Self::WORDS_PER_NODE)
            .expect("hxnode array size fits");
        let block = AllocBlock::new(allocation_type, words);
        Self { block, len: 0 }
    }

    /// Initialize the next record in the leaf loop.
    #[inline(always)]
    pub fn push(&mut self, node: HxNode) {
        assert!(self.len < self.block.len() / Self::WORDS_PER_NODE);
        let slot = self
            .block
            .as_mut_ptr()
            .cast::<HxNode>()
            .wrapping_add(self.len);
        // SAFETY: the next record fits in the exclusively owned, word-aligned block.
        unsafe { slot.write(node) };
        self.len += 1;
    }

    /// Restrict the active range to the compacted prefix, keeping the original allocation.
    pub(crate) fn truncate(&mut self, size: usize) {
        debug_assert!(size <= self.len);
        self.len = size;
    }
}

impl Deref for HxNodeArray {
    type Target = [HxNode];

    #[inline(always)]
    fn deref(&self) -> &Self::Target {
        // SAFETY: `len` covers only initialized records in the live block.
        unsafe { std::slice::from_raw_parts(self.block.as_ptr().cast::<HxNode>(), self.len) }
    }
}

impl DerefMut for HxNodeArray {
    #[inline(always)]
    fn deref_mut(&mut self) -> &mut Self::Target {
        // SAFETY: `len` covers initialized records and the borrow is exclusive.
        unsafe {
            std::slice::from_raw_parts_mut(self.block.as_mut_ptr().cast::<HxNode>(), self.len)
        }
    }
}
