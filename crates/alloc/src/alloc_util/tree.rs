//! The intrusive red-black tree of free blocks and carriers.
//! Port of erts/emulator/beam/erl_ao_firstfit_alloc.c and erl_bestfit_alloc.c (tree ops), OTP-29.1.1.
//! `tn` turns an intrusive allocator tree link into its node pointer.

use super::layout::{
    AOFF_FLAGS_WORD, AOFF_LEFT_WORD, AOFF_PARENT_WORD, AOFF_RIGHT_WORD, BF_NEXT_WORD,
    MBC_FBLK_SZ_MASK, RED, TREE_FLAGS_WORD, TREE_LEFT_WORD, TREE_NODE, TREE_PARENT_WORD,
    TREE_RIGHT_WORD,
};
use super::strategy::is_aoff;
use super::{AllctrState, FF_AGEFF, FF_AOFF, FF_BF, WORD};
use crate::raw::{CarrierRef, NODE_WORDS, NodeRef};
use crate::typed::allocator_abort;
use std::cell::Cell;

/// A free-block tree node (aoff red-black tree or bestfit tree) with the strategy's field layout:
/// `A` selects the aoff layout, where `flags` and `max_sz` share a word as two 32-bit halves.
/// Port of `AOFF_RBTree_t`/`RBTree_t`, erl_ao_firstfit_alloc.c and erl_bestfit_alloc.c.
#[derive(Clone, Copy)]
pub(super) struct TNode<const A: bool> {
    pub(super) raw: NodeRef,
}

impl<const A: bool> TNode<A> {
    const PARENT: usize = if A {
        AOFF_PARENT_WORD
    } else {
        TREE_PARENT_WORD
    };
    const LEFT: usize = if A { AOFF_LEFT_WORD } else { TREE_LEFT_WORD };
    const RIGHT: usize = if A { AOFF_RIGHT_WORD } else { TREE_RIGHT_WORD };
    const FLAGS: usize = if A { AOFF_FLAGS_WORD } else { TREE_FLAGS_WORD };

    #[inline(always)]
    pub(super) fn key(self) -> usize {
        self.raw.key()
    }

    #[inline(always)]
    pub(super) fn parent(self) -> usize {
        self.raw.word(Self::PARENT)
    }

    #[inline(always)]
    pub(super) fn left(self) -> usize {
        self.raw.word(Self::LEFT)
    }

    #[inline(always)]
    pub(super) fn right(self) -> usize {
        self.raw.word(Self::RIGHT)
    }

    #[inline(always)]
    pub(super) fn set_parent(self, value: usize) {
        self.raw.set_word(Self::PARENT, value)
    }

    #[inline(always)]
    pub(super) fn set_left(self, value: usize) {
        self.raw.set_word(Self::LEFT, value)
    }

    #[inline(always)]
    pub(super) fn set_right(self, value: usize) {
        self.raw.set_word(Self::RIGHT, value)
    }

    #[inline(always)]
    fn flags(self) -> usize {
        if A {
            self.raw.load::<u32>(Self::FLAGS * WORD) as usize
        } else {
            self.raw.word(Self::FLAGS)
        }
    }

    /// Sets the color/node bits; the aoff `max_sz` in the upper half is kept.
    #[inline(always)]
    fn set_flags(self, value: usize) {
        if A {
            self.raw.store::<u32>(Self::FLAGS * WORD, value as u32);
        } else {
            self.raw.set_word(Self::FLAGS, value);
        }
    }

    #[inline(always)]
    fn is_red(self) -> bool {
        self.flags() & RED != 0
    }

    /// SET_RED of erl_ao_firstfit_alloc.c.
    #[inline(always)]
    fn set_red(self) {
        self.set_flags(self.flags() | RED);
    }

    /// SET_BLACK of erl_ao_firstfit_alloc.c.
    #[inline(always)]
    fn set_black(self) {
        self.set_flags(self.flags() & !RED);
    }

    #[inline(always)]
    pub(super) fn size(self) -> usize {
        self.raw.word(0) & MBC_FBLK_SZ_MASK
    }

    #[inline(always)]
    pub(super) fn max(self) -> usize {
        self.raw.load::<u32>(AOFF_FLAGS_WORD * WORD + 4) as usize
    }

    #[inline(always)]
    pub(super) fn set_max(self, max_size: usize) {
        self.raw
            .store::<u32>(AOFF_FLAGS_WORD * WORD + 4, max_size as u32);
    }

    #[inline(always)]
    pub(super) fn next(self) -> usize {
        self.raw.word(BF_NEXT_WORD)
    }

    #[inline(always)]
    pub(super) fn set_next(self, value: usize) {
        self.raw.set_word(BF_NEXT_WORD, value)
    }
}

impl AllctrState {
    #[inline]
    fn tree_word(&self, word: usize) -> usize {
        if is_aoff(self.strategy) {
            match word {
                TREE_PARENT_WORD => AOFF_PARENT_WORD,
                TREE_LEFT_WORD => AOFF_LEFT_WORD,
                TREE_RIGHT_WORD => AOFF_RIGHT_WORD,
                TREE_FLAGS_WORD => AOFF_FLAGS_WORD,
                other => other,
            }
        } else {
            word
        }
    }

    /// The tree node at `key`, then its fields are plain loads, like the pointer dereference of
    /// the C code. The tree owns the links until the block or carrier is unlinked.
    // Port of erts/emulator/beam/erl_ao_firstfit_alloc.c (aoff_unlink_free_block,
    // lower_max_size), OTP-29.1.1.
    #[inline(always)]
    #[allow(unsafe_code)]
    pub(super) fn tn<const A: bool>(&self, key: usize) -> TNode<A> {
        debug_assert!(key.is_multiple_of(WORD), "unaligned tree link {key:#x}");
        // SAFETY: `key` is a link of a tree this allocator maintains, or the address of the
        // carrier tree node in the header of an indexed carrier. Both are word aligned and lie
        // inside a carrier that stays indexed, and so mapped, while the tree refers to them: a
        // carrier is unlinked from the carrier tree and its blocks are unlinked from its block
        // tree before it is unindexed and released.
        let raw = unsafe { NodeRef::at(key) };
        TNode { raw }
    }

    /// Resolves the pooled node of a carrier already reached through its owner's tree operation.
    #[inline(always)]
    #[allow(unsafe_code)]
    pub(super) fn tn_in_carrier<const A: bool>(&self, key: usize, carrier: CarrierRef) -> TNode<A> {
        debug_assert!(
            NodeRef::lies_within(carrier, key),
            "pooled tree link {key:#x}"
        );
        // SAFETY: `key` is the pooled tree node in the header of `carrier`, which the caller
        // reached through its owner's live tree operation; the carrier stays mapped while pooled.
        let raw = unsafe { NodeRef::at(key) };
        TNode { raw }
    }

    /// Whether the `NODE_WORDS` words at `key` lie inside one carrier of the instance, word
    /// aligned. The validator uses this before dereferencing potentially corrupt links.
    fn is_tree_node_address(&self, key: usize) -> bool {
        self.carrier_of(key).is_some_and(|crr| {
            key.is_multiple_of(WORD) && key + NODE_WORDS * WORD <= crr.start() + crr.size()
        }) || (key.is_multiple_of(WORD) && self.pool_side_carrier(key).is_some())
    }

    /// `IS_RED` of erl_ao_firstfit_alloc.c: a null link is black.
    #[inline(always)]
    fn red<const A: bool>(&self, link: usize) -> bool {
        link != 0 && self.tn::<A>(link).is_red()
    }

    #[inline(always)]
    pub(super) fn node_word(&self, node: usize, word: usize) -> usize {
        self.word_at(node, self.tree_word(word))
    }

    /// Whether `node` is the carrier tree node of a multiblock carrier (`AOFF_Carrier_t.rbt_node`).
    pub(super) fn is_aoff_carrier_node(&self, node: usize) -> bool {
        is_aoff(self.strategy)
            && self
                .carrier_of(node)
                .is_some_and(|crr| !crr.is_sbc() && node == crr.aoff_tree_node())
    }

    // Port of erts/emulator/beam/erl_ao_firstfit_alloc.c (cmp_blocks), OTP-29.1.1.
    #[inline(always)]
    fn cmp_blocks<const A: bool>(
        order: usize,
        blk: TNode<A>,
        size: usize,
        other: TNode<A>,
    ) -> isize {
        if A && order == FF_AGEFF {
            let diff = blk.next().wrapping_sub(other.next()) as isize;
            if diff != 0 {
                return diff;
            }
        } else if !A || order != FF_AOFF {
            let diff = size.wrapping_sub(other.size()) as isize;
            if diff != 0 || order == FF_BF {
                return diff;
            }
        }
        blk.key().wrapping_sub(other.key()) as isize
    }

    /// Port of rbt_insert, erl_ao_firstfit_alloc.c, OTP-29.1.1, and tree_insert_fixup, which only
    /// runs when the new red node's parent is red. The aoff `max_sz` is raised on the way down,
    /// so no walk to the root follows.
    #[inline(never)]
    pub(super) fn insert_tree_node<const A: bool>(
        &self,
        root: &Cell<usize>,
        node: usize,
        size: usize,
        order: usize,
    ) {
        let blk = self.tn::<A>(node);
        blk.set_flags(0);
        blk.set_left(0);
        blk.set_right(0);
        if A {
            blk.set_max(size);
        }
        let root_node = root.get();
        if root_node == 0 {
            blk.set_parent(0);
            blk.set_black();
            root.set(node);
        } else {
            let mut x = self.tn::<A>(root_node);
            let go_left = loop {
                if A && x.max() < size {
                    x.set_max(size);
                }
                let diff = Self::cmp_blocks(order, blk, size, x);
                if diff == 0 {
                    debug_assert_eq!(order, FF_BF);
                    let head_next = x.next();
                    blk.set_parent(x.key());
                    blk.set_next(head_next);
                    if head_next != 0 {
                        self.tn::<A>(head_next).set_parent(node);
                    }
                    x.set_next(node);
                    return;
                }
                let go_left = diff < 0;
                let child = if go_left { x.left() } else { x.right() };
                if child == 0 {
                    break go_left;
                }
                x = self.tn::<A>(child);
            };
            blk.set_parent(x.key());
            if go_left {
                x.set_left(node);
            } else {
                x.set_right(node);
            }
            blk.set_red();
            if x.is_red() {
                self.insert_fixup(root, blk);
            }
        }
        if order == FF_BF {
            blk.set_flags(blk.flags() | TREE_NODE);
            blk.set_next(0);
        }
    }

    /// Port of aoff_unlink_free_block, erl_ao_firstfit_alloc.c, OTP-29.1.1, and of the tree part of
    /// bf_unlink_free_block, erl_bestfit_alloc.c, OTP-29.1.1.
    #[inline(always)]
    pub(super) fn unlink_tree_node<const A: bool>(
        &self,
        root: &Cell<usize>,
        node: usize,
        bestfit: bool,
    ) -> bool {
        let del = self.tn::<A>(node);
        if bestfit {
            if del.flags() & TREE_NODE == 0 {
                let prev = del.parent();
                let next = del.next();
                debug_assert_ne!(prev, 0, "list member {node:#x} without a head");
                self.tn::<A>(prev).set_next(next);
                if next != 0 {
                    self.tn::<A>(next).set_parent(prev);
                }
                return false;
            }
            let next = del.next();
            if next != 0 {
                let new = self.tn::<A>(next);
                self.replace_tree_node(root, del, new);
                return false;
            }
        }
        self.delete_tree_node(root, del);
        true
    }

    /// `red` for the validator, which follows links that may be corrupt: the node address is
    /// checked first.
    pub(super) fn is_red(&self, node: usize) -> bool {
        if node != 0 && !self.is_tree_node_address(node) {
            allocator_abort("Invalid free index tree node address");
        }
        if is_aoff(self.strategy) {
            self.red::<true>(node)
        } else {
            self.red::<false>(node)
        }
    }

    /// Port of left_rotate, erl_ao_firstfit_alloc.c, OTP-29.1.1.
    #[inline(always)]
    fn rotate_left<const A: bool>(&self, root: &Cell<usize>, x: TNode<A>) {
        let y_key = x.right();
        let y = self.tn::<A>(y_key);
        let beta = y.left();
        x.set_right(beta);
        if beta != 0 {
            self.tn::<A>(beta).set_parent(x.key());
        }
        let parent = x.parent();
        y.set_parent(parent);
        if parent == 0 {
            root.set(y_key);
        } else {
            let p = self.tn::<A>(parent);
            if x.key() == p.left() {
                p.set_left(y_key);
            } else {
                p.set_right(y_key);
            }
        }
        y.set_left(x.key());
        x.set_parent(y_key);
        if A {
            y.set_max(x.max());
            let max = self.node_max_size(x);
            x.set_max(max);
        }
    }

    /// Port of right_rotate, erl_ao_firstfit_alloc.c, OTP-29.1.1.
    #[inline(always)]
    fn rotate_right<const A: bool>(&self, root: &Cell<usize>, x: TNode<A>) {
        let y_key = x.left();
        let y = self.tn::<A>(y_key);
        let beta = y.right();
        x.set_left(beta);
        if beta != 0 {
            self.tn::<A>(beta).set_parent(x.key());
        }
        let parent = x.parent();
        y.set_parent(parent);
        if parent == 0 {
            root.set(y_key);
        } else {
            let p = self.tn::<A>(parent);
            if x.key() == p.right() {
                p.set_right(y_key);
            } else {
                p.set_left(y_key);
            }
        }
        y.set_right(x.key());
        x.set_parent(y_key);
        if A {
            y.set_max(x.max());
            let max = self.node_max_size(x);
            x.set_max(max);
        }
    }

    #[inline(always)]
    fn node_max_size<const A: bool>(&self, x: TNode<A>) -> usize {
        let mut sz = x.size();
        let left = x.left();
        if left != 0 {
            sz = sz.max(self.tn::<A>(left).max());
        }
        let right = x.right();
        if right != 0 {
            sz = sz.max(self.tn::<A>(right).max());
        }
        sz
    }

    #[inline(always)]
    pub(super) fn lower_max_size<const A: bool>(&self, node: TNode<A>, stop_at: usize) {
        let old_max = node.max();
        let new_max = self.node_max_size(node);
        if new_max < old_max {
            node.set_max(new_max);
            let mut x = node;
            loop {
                let parent = x.parent();
                if parent == stop_at {
                    break;
                }
                x = self.tn::<A>(parent);
                if x.max() != old_max {
                    break;
                }
                let max = self.node_max_size(x);
                x.set_max(max);
            }
        }
    }

    /// Port of tree_insert_fixup, erl_ao_firstfit_alloc.c, OTP-29.1.1.
    fn insert_fixup<const A: bool>(&self, root: &Cell<usize>, blk: TNode<A>) {
        let mut x = blk;
        loop {
            let parent = self.tn::<A>(x.parent());
            let grand = self.tn::<A>(parent.parent());
            if parent.key() == grand.left() {
                let y_key = grand.right();
                if self.red::<A>(y_key) {
                    self.tn::<A>(y_key).set_black();
                    parent.set_black();
                    grand.set_red();
                    x = grand;
                } else {
                    if x.key() == parent.right() {
                        x = parent;
                        self.rotate_left(root, x);
                    }
                    let parent = self.tn::<A>(x.parent());
                    let grand = self.tn::<A>(parent.parent());
                    parent.set_black();
                    grand.set_red();
                    self.rotate_right(root, grand);
                    break;
                }
            } else {
                let y_key = grand.left();
                if self.red::<A>(y_key) {
                    self.tn::<A>(y_key).set_black();
                    parent.set_black();
                    grand.set_red();
                    x = grand;
                } else {
                    if x.key() == parent.left() {
                        x = parent;
                        self.rotate_right(root, x);
                    }
                    let parent = self.tn::<A>(x.parent());
                    let grand = self.tn::<A>(parent.parent());
                    parent.set_black();
                    grand.set_red();
                    self.rotate_left(root, grand);
                    break;
                }
            }
            if !self.red::<A>(x.parent()) {
                break;
            }
        }
        self.tn::<A>(root.get()).set_black();
    }

    /// Port of replace, erl_ao_firstfit_alloc.c, OTP-29.1.1: `new` takes over every link, the color
    /// and the max of `old`. The block header of `new` is not changed.
    #[inline(always)]
    fn replace_tree_node<const A: bool>(&self, root: &Cell<usize>, old: TNode<A>, new: TNode<A>) {
        let parent = old.parent();
        if parent == 0 {
            root.set(new.key());
        } else {
            let p = self.tn::<A>(parent);
            if old.key() == p.left() {
                p.set_left(new.key());
            } else {
                p.set_right(new.key());
            }
        }
        let left = old.left();
        if left != 0 {
            self.tn::<A>(left).set_parent(new.key());
        }
        let right = old.right();
        if right != 0 {
            self.tn::<A>(right).set_parent(new.key());
        }
        new.set_flags(old.flags());
        new.set_parent(parent);
        new.set_right(right);
        new.set_left(left);
        if A {
            new.set_max(old.max());
        }
    }

    /// Port of rbt_delete, erl_ao_firstfit_alloc.c, OTP-29.1.1. The sentinel `null_x` of the C code
    /// is the pair (`x`, `x_parent`) here. The aoff `max_sz` is lowered right after the splice,
    /// where each walk stops as soon as an ancestor keeps its value.
    #[inline(never)]
    pub(super) fn delete_tree_node<const A: bool>(&self, root: &Cell<usize>, z: TNode<A>) {
        let node = z.key();
        let z_right = z.right();
        let y = if z.left() == 0 || z_right == 0 {
            z
        } else {
            let mut y = self.tn::<A>(z_right);
            loop {
                let left = y.left();
                if left == 0 {
                    break y;
                }
                y = self.tn::<A>(left);
            }
        };
        let y_left = y.left();
        let x = if y_left != 0 { y_left } else { y.right() };
        let spliced_is_black = !y.is_red();
        let y_parent = y.parent();
        let mut x_parent = y_parent;
        if x != 0 {
            self.tn::<A>(x).set_parent(y_parent);
        }
        if y_parent == 0 {
            root.set(x);
        } else {
            let p = if y_parent == node {
                z
            } else {
                self.tn::<A>(y_parent)
            };
            if y.key() == p.left() {
                p.set_left(x);
            } else {
                p.set_right(x);
            }
            if A && y_parent != node {
                self.lower_max_size(p, if y.key() == node { 0 } else { node });
            }
        }
        if y.key() != node {
            self.replace_tree_node(root, z, y);
            if A {
                self.lower_max_size(y, 0);
            }
            if x_parent == node {
                x_parent = y.key();
            }
        }
        if spliced_is_black {
            self.delete_fixup::<A>(root, x, x_parent);
        }
    }

    /// The fixup loop of rbt_delete, erl_ao_firstfit_alloc.c, OTP-29.1.1.
    fn delete_fixup<const A: bool>(&self, root: &Cell<usize>, mut x: usize, mut x_parent: usize) {
        while x_parent != 0 && !self.red::<A>(x) {
            let parent = self.tn::<A>(x_parent);
            if x == parent.left() {
                let mut y = self.tn::<A>(parent.right());
                if y.is_red() {
                    y.set_black();
                    parent.set_red();
                    self.rotate_left(root, parent);
                    y = self.tn::<A>(parent.right());
                }
                let y_left = y.left();
                let y_right = y.right();
                if !self.red::<A>(y_left) && !self.red::<A>(y_right) {
                    y.set_red();
                    x = x_parent;
                    x_parent = parent.parent();
                } else {
                    if !self.red::<A>(y_right) {
                        self.tn::<A>(y_left).set_black();
                        y.set_red();
                        self.rotate_right(root, y);
                        y = self.tn::<A>(parent.right());
                    }
                    if parent.is_red() {
                        parent.set_black();
                        y.set_red();
                    }
                    self.tn::<A>(y.right()).set_black();
                    self.rotate_left(root, parent);
                    x = root.get();
                    break;
                }
            } else {
                let mut y = self.tn::<A>(parent.left());
                if y.is_red() {
                    y.set_black();
                    parent.set_red();
                    self.rotate_right(root, parent);
                    y = self.tn::<A>(parent.left());
                }
                let y_right = y.right();
                let y_left = y.left();
                if !self.red::<A>(y_right) && !self.red::<A>(y_left) {
                    y.set_red();
                    x = x_parent;
                    x_parent = parent.parent();
                } else {
                    if !self.red::<A>(y_left) {
                        self.tn::<A>(y_right).set_black();
                        y.set_red();
                        self.rotate_left(root, y);
                        y = self.tn::<A>(parent.left());
                    }
                    if parent.is_red() {
                        parent.set_black();
                        y.set_red();
                    }
                    self.tn::<A>(y.left()).set_black();
                    self.rotate_right(root, parent);
                    x = root.get();
                    break;
                }
            }
        }
        if x != 0 {
            self.tn::<A>(x).set_black();
        }
    }
}
