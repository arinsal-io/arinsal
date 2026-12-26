//! HAMT insertion: one walk down to the place of the key, one allocation, and a copy of every
//! node of that path.
//!
//! Port of erts/emulator/beam/erl_map.c (`erts_hashmap_insert`, `erts_hashmap_insert_down`,
//! `erts_hashmap_insert_up`), OTP-29.1.1. The new map has the nodes and the size of erts'. The way
//! down keeps the path in an array, one entry for a level, in place of a stack with entries of
//! several kinds, and nodes are copied in blocks; see `docs/runtime/map-lookup.md`.

use super::{
    HAMT_MAX_LEVEL, MAP_HEADER_HAMT_HEAD_ARRAY, boxed, cons, hashmap_bitcount, hashmap_index,
    read_word,
};
use crate::{exact_cmp, header};
use arinsal_term::raw::term_from_bits;
use arinsal_term::{Header, HeapAlloc, Term, exact_eq, internal_hash};

/// `Map#{Key => Value}` / `Map#{Key := Value}` on a HAMT: the new map, the same map if it has the
/// pair already, or `THE_NON_VALUE` if `is_update` and the key is absent.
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
    let hash = internal_hash(key);
    #[cfg(target_arch = "x86_64")]
    if std::arch::is_x86_feature_detected!("popcnt") {
        // SAFETY: the processor has the instruction.
        return unsafe { insert_popcnt(map, key, hash, value, is_update, heap) };
    }
    insert(map, key, hash, value, is_update, heap)
}

/// [`insert`] with the children of a node counted by one instruction.
///
/// # Safety
/// The processor has `popcnt`.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "popcnt")]
unsafe fn insert_popcnt<H: HeapAlloc + ?Sized>(
    map: Term,
    key: Term,
    hash: u64,
    value: Term,
    is_update: bool,
    heap: &mut H,
) -> Term {
    insert(map, key, hash, value, is_update, heap)
}

/// A node on the way to the key.
#[derive(Clone, Copy)]
struct Step {
    node: *const u64,
    /// The number of children before the key's.
    slot: u32,
    /// The number of children.
    children: u32,
}

/// What the walk found below the last node of the path.
#[derive(Clone, Copy)]
enum Found {
    /// No child for the key's digit.
    Empty,
    /// The leaf of the key, with another value.
    Key,
    /// The leaf of another key, and the hash of that.
    Leaf(Term, u64),
    /// A collision node, where the leaf belongs at `slot`; `present` if it is there already.
    Collision {
        node: *const u64,
        slot: usize,
        present: bool,
    },
}

// Port of erts/emulator/beam/erl_map.c:2522-2670 (erts_hashmap_insert_down), OTP-29.1.1.
#[inline(always)]
fn insert<H: HeapAlloc + ?Sized>(
    map: Term,
    key: Term,
    hash: u64,
    value: Term,
    is_update: bool,
    heap: &mut H,
) -> Term {
    const NO_STEP: Step = Step {
        node: std::ptr::null(),
        slot: 0,
        children: 0,
    };
    let mut path = [NO_STEP; HAMT_MAX_LEVEL];
    let mut levels = 0;
    // The leaf.
    let mut words = 2;
    let mut node = map;
    let found = loop {
        // SAFETY: a live boxed node of the HAMT.
        let ptr = unsafe { node.raw_ptr() };
        let hdr = Header::from_bits(read_word(ptr, 0));
        let Some(step) = path.get_mut(levels) else {
            break search_collision_node(ptr, hdr.arityval(), key);
        };
        let bitmap = hdr.hamt_bitmap();
        let bit = 1_u16 << hashmap_index(hash >> (4 * levels));
        // The root has a size word before its children.
        let first = if levels == 0 { 2 } else { 1 };
        *step = Step {
            node: ptr,
            slot: hashmap_bitcount(bitmap & (bit - 1)),
            children: hashmap_bitcount(bitmap),
        };
        levels += 1;
        words += first + step.children as usize;
        if bitmap & bit == 0 {
            break Found::Empty;
        }
        node = term_from_bits(read_word(ptr, first + step.slot as usize));
        if node.tagged_word() & 3 == 1 {
            let other = leaf_key(node);
            if !exact_eq(other, key) {
                if is_update {
                    return Term::NON_VALUE;
                }
                break Found::Leaf(node, internal_hash(other));
            }
            if leaf_value(node) == value {
                return map;
            }
            break Found::Key;
        }
    };

    // How many levels the hashes of the key and of the other leaf's key have in common below the
    // path.
    let mut common = 0;
    let is_new = match found {
        Found::Key => false,
        Found::Empty => {
            words += 1;
            true
        }
        Found::Leaf(_, other_hash) => {
            common = (hash ^ other_hash).trailing_zeros() as usize / 4 - levels;
            words += 2 * common + 3;
            true
        }
        Found::Collision {
            node,
            slot,
            present,
        } => {
            let leaves = Header::from_bits(read_word(node, 0)).arityval();
            if present {
                let leaf = term_from_bits(read_word(node, 1 + slot));
                if leaf_value(leaf) == value {
                    return map;
                }
            }
            words += 1 + leaves + usize::from(!present);
            !present
        }
    };
    if is_new && is_update {
        return Term::NON_VALUE;
    }

    let hp = heap.alloc_halloc(words);
    build(hp, &path[..levels], found, common, hash, key, value)
}

/// The words of a `[Key | Value]` leaf.
#[inline(always)]
fn leaf_words(leaf: Term) -> *const u64 {
    // SAFETY: a list among the children of a live node is a leaf.
    unsafe { leaf.raw_ptr() }
}

#[inline(always)]
fn leaf_key(leaf: Term) -> Term {
    term_from_bits(read_word(leaf_words(leaf), 0))
}

#[inline(always)]
fn leaf_value(leaf: Term) -> Term {
    term_from_bits(read_word(leaf_words(leaf), 1))
}

/// Where the leaf of `key` belongs in a collision node, whose leaves are in the order of keys.
// Port of erts/emulator/beam/erl_map.c:2609-2640 (erts_hashmap_insert_down, collision node),
// OTP-29.1.1.
#[cold]
#[inline(never)]
fn search_collision_node(node: *const u64, leaves: usize, key: Term) -> Found {
    for slot in 0..leaves {
        let leaf = term_from_bits(read_word(node, 1 + slot));
        let order = exact_cmp(key, leaf_key(leaf), false);
        if order <= 0 {
            return Found::Collision {
                node,
                slot,
                present: order == 0,
            };
        }
    }
    Found::Collision {
        node,
        slot: leaves,
        present: false,
    }
}

/// Builds the leaf, what is new below the path, and a copy of the path, from the leaf up.
// Port of erts/emulator/beam/erl_map.c:2672-2794 (erts_hashmap_insert_up), OTP-29.1.1.
// `hp` has the words that `insert` counted.
#[inline(always)]
fn build(
    mut hp: *mut u64,
    path: &[Step],
    found: Found,
    common: usize,
    hash: u64,
    key: Term,
    value: Term,
) -> Term {
    write_word(hp, 0, key.tagged_word());
    write_word(hp, 1, value.tagged_word());
    let mut child = cons(hp).tagged_word();
    hp = hp.wrapping_add(2);

    let mut path = path;
    match found {
        Found::Key => {}
        Found::Empty => {
            let (last, above) = path.split_last().expect("a path starts at the root");
            path = above;
            let is_root = path.is_empty();
            let first = if is_root { 2 } else { 1 };
            let (slot, children) = (last.slot as usize, last.children as usize);
            let hdr = Header::from_bits(read_word(last.node, 0));
            let bitmap = hdr.hamt_bitmap() | 1 << hashmap_index(hash >> (4 * path.len()));
            write_word(
                hp,
                0,
                match (is_root, bitmap) {
                    (true, u16::MAX) => MAP_HEADER_HAMT_HEAD_ARRAY,
                    (true, _) => header(3, bitmap),
                    (false, _) => header(1, bitmap),
                },
            );
            if is_root {
                write_word(hp, 1, read_word(last.node, 1) + 1);
            }
            // One loop for the children before and after the new one: its length is easier to
            // predict than the place of the key.
            for index in 0..=children {
                // The word before the first child is there to be read, and is overwritten.
                let from = first + index - usize::from(index >= slot);
                write_word(hp, first + index, read_word(last.node, from));
            }
            write_word(hp, first + slot, child);
            child = boxed(hp).tagged_word();
            hp = hp.wrapping_add(first + children + 1);
        }
        Found::Leaf(leaf, other_hash) => {
            let level = path.len() + common;
            let (hdr, leaf_first) = if level < HAMT_MAX_LEVEL {
                let digit = hashmap_index(hash >> (4 * level));
                let other_digit = hashmap_index(other_hash >> (4 * level));
                (
                    header(1, 1 << digit | 1 << other_digit),
                    digit < other_digit,
                )
            } else {
                (2 << 6, exact_cmp(key, leaf_key(leaf), false) < 0)
            };
            write_word(hp, 0, hdr);
            write_word(hp, 1 + usize::from(!leaf_first), child);
            write_word(hp, 1 + usize::from(leaf_first), leaf.tagged_word());
            child = boxed(hp).tagged_word();
            hp = hp.wrapping_add(3);
            for level in (path.len()..level).rev() {
                write_word(hp, 0, header(1, 1 << hashmap_index(hash >> (4 * level))));
                write_word(hp, 1, child);
                child = boxed(hp).tagged_word();
                hp = hp.wrapping_add(2);
            }
        }
        Found::Collision {
            node,
            slot,
            present,
        } => {
            let leaves = Header::from_bits(read_word(node, 0)).arityval();
            let new_leaves = leaves + usize::from(!present);
            write_word(hp, 0, (new_leaves as u64) << 6);
            for index in 0..slot {
                write_word(hp, 1 + index, read_word(node, 1 + index));
            }
            write_word(hp, 1 + slot, child);
            for index in slot + usize::from(present)..leaves {
                let to = 1 + index + usize::from(!present);
                write_word(hp, to, read_word(node, 1 + index));
            }
            child = boxed(hp).tagged_word();
            hp = hp.wrapping_add(1 + new_leaves);
        }
    }

    // The nodes that get one new child in the place of an old one.
    if let Some((root, inner)) = path.split_first() {
        for step in inner.iter().rev() {
            write_word(hp, 0, read_word(step.node, 0));
            copy_children(hp.wrapping_add(1), step.node.wrapping_add(1), step.children);
            write_word(hp, 1 + step.slot as usize, child);
            child = boxed(hp).tagged_word();
            hp = hp.wrapping_add(1 + step.children as usize);
        }
        let is_new = !matches!(found, Found::Key | Found::Collision { present: true, .. });
        write_word(hp, 0, read_word(root.node, 0));
        write_word(hp, 1, read_word(root.node, 1) + u64::from(is_new));
        copy_children(hp.wrapping_add(2), root.node.wrapping_add(2), root.children);
        write_word(hp, 2 + root.slot as usize, child);
        child = boxed(hp).tagged_word();
    }
    term_from_bits(child)
}

#[inline(always)]
fn write_word(words: *mut u64, index: usize, word: u64) {
    // SAFETY: `build` writes within the words that `insert` counted and reserved.
    unsafe { words.wrapping_add(index).write(word) }
}

/// Copies the 1 to 16 children of a node: two blocks of one size that may overlap, so that the
/// number of children decides at most one unpredictable branch.
#[inline(always)]
fn copy_children(to: *mut u64, from: *const u64, children: u32) {
    #[inline(always)]
    fn ends<const N: usize>(to: *mut u64, from: *const u64, children: usize) {
        let last = children - N;
        // SAFETY: the node has at least N children, all of them initialized words.
        let head = unsafe { from.cast::<[u64; N]>().read() };
        // SAFETY: the last N children of the same node.
        let tail = unsafe { from.wrapping_add(last).cast::<[u64; N]>().read() };
        // SAFETY: `insert` reserved room for as many children in the new node.
        unsafe { to.cast::<[u64; N]>().write(head) };
        // SAFETY: the last N children of the same new node.
        unsafe { to.wrapping_add(last).cast::<[u64; N]>().write(tail) };
    }
    let children = children as usize;
    match children {
        8.. => ends::<8>(to, from, children),
        4.. => ends::<4>(to, from, children),
        2.. => ends::<2>(to, from, children),
        _ => ends::<1>(to, from, children),
    }
}
