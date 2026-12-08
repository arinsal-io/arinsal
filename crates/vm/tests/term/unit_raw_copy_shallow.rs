//! Unit tests of `arinsal_term` shallow block copies (`crates/term/src/raw/copy.rs`), on the
//! runtime of the one VM image.

use arinsal_term::{Term, VecHeap};
use arinsal_term::{copy_shallow, shallow_copyable};

/// `_TAG_HEADER_FLOAT` (erl_term.h).
const FLOAT: u64 = 0x18;
/// `_TAG_HEADER_SUB_BITS` (erl_term.h).
const SUB_BITS: u64 = 0x24;
/// `_TAG_HEADER_BIN_REF` (erl_term.h).
const BIN_REF: u64 = 0x28;
/// `ERTS_REF_THING_HEADER` (erl_term.h): arity 2, `_TAG_HEADER_REF`.
const REF_THING_HEADER: u64 = (2 << 6) | 0x10;

/// `make_boxed`/`make_list` (erl_term.h): the term at `ptr` with primary tag `tag`.
fn from_ptr(ptr: *const u64, tag: u64) -> Term {
    // SAFETY: every caller passes a word of a block that outlives the term.
    unsafe { Term::from_raw_bits(ptr as u64 + tag) }
}

fn block_root(block: &[u64]) -> Term {
    from_ptr(block.as_ptr(), 2)
}

#[test]
fn rejects_blocks_that_are_not_self_contained() {
    // A tuple whose element points outside the block.
    let outside = 0x1000_0000_u64 | 2;
    let block = [1 << 6, outside];
    assert!(!shallow_copyable(block_root(&block), &block));
    // A tuple of one immediate is a block.
    let block = [1 << 6, Term::small(5).unwrap().word()];
    assert!(shallow_copyable(block_root(&block), &block));
    // A thing cut off by the end of the block (float header, no payload).
    let block = [(1 << 6) | FLOAT];
    assert!(!shallow_copyable(block_root(&block), &block));
    // A root that is not the first word.
    let block = [1 << 6, Term::small(5).unwrap().word()];
    assert!(!shallow_copyable(
        from_ptr(block.as_ptr().wrapping_add(1), 2),
        &block
    ));
}

#[test]
fn accepts_off_heap_things_and_rejects_foreign_originals() {
    let block = [REF_THING_HEADER, 0, 0];
    assert!(shallow_copyable(block_root(&block), &block));
    let block = [(2 << 6) | BIN_REF, 0, 0];
    assert!(shallow_copyable(block_root(&block), &block));
    // A sub-bitstring whose original lies outside the block is not self-contained.
    let block = [(4 << 6) | SUB_BITS, 0, 0, 0, Term::small(1).unwrap().word()];
    assert!(!shallow_copyable(block_root(&block), &block));
}

#[test]
fn copies_internal_pointers_to_the_new_block() {
    arinsal_vm::nif_test_support::start_nif_test_scheduler();
    // {1, [2]} laid out as tuple (3 words) followed by one cons cell.
    let mut block = [0_u64; 5];
    let cell = block.as_ptr().wrapping_add(3).cast_mut();
    block[0] = 2 << 6;
    block[1] = Term::small(1).unwrap().word();
    block[2] = from_ptr(cell, 1).word();
    block[3] = Term::small(2).unwrap().word();
    block[4] = Term::NIL.word();
    let root = block_root(&block);
    assert!(shallow_copyable(root, &block));
    let mut dst = VecHeap::new();
    let copy = copy_shallow(root, &block, &mut dst);
    assert_ne!(copy.word(), root.word());
    assert_eq!(
        arinsal_term::to_owned(copy).unwrap(),
        arinsal_term::to_owned(root).unwrap()
    );
}
