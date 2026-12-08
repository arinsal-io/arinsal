// Port of erts/emulator/beam/erl_bif_lists.c and erl_rbtree.h, OTP-29.1.1.

use super::{Cons, SubtractContext, Term, bif_reds_left, is_list};
use super::{set_result_cdr, subtract_add_to_result};
use crate::natives::bif::bump_reds;
use arinsal_alloc::typed::{ErtsAlcType, erts_alloc_enomem, erts_alloc_fnf, erts_free};
use arinsal_term::{cmp_compound, global_atoms};
use std::mem::MaybeUninit;
use std::ptr::{NonNull, null_mut};

/// `subtract_tree_t` in erl_bif_lists.c:390-398.
#[repr(C)]
struct Node {
    parent: *mut Node,
    left: *mut Node,
    right: *mut Node,
    is_red: i32,
    key: Term,
    count: usize,
}

/// `ErtsSubtractContext.u.rhs_set` in erl_bif_lists.c:418-425.
#[repr(C)]
#[derive(Default)]
pub(super) struct SubtractTree {
    tree: *mut Node,
    alloc_start: *mut Node,
    alloc: *mut Node,
}

// SAFETY: the set owns its node array. The trap context moves it with the process,
// which runs on only one scheduler at a time and keeps the key terms alive.
unsafe impl Send for SubtractTree {}

impl SubtractTree {
    /// Reserve the RHS node array at entry to the build stage.
    // Port of erl_bif_lists.c:798 (subtract_enter_set_build), OTP-29.1.1.
    pub(super) fn with_capacity(capacity: usize) -> Self {
        let bytes = capacity * size_of::<Node>();
        let alloc_start = erts_alloc_fnf(ErtsAlcType::LIST_TRAP, bytes)
            .unwrap_or_else(|_| erts_alloc_enomem(ErtsAlcType::LIST_TRAP, bytes))
            .cast::<Node>()
            .as_ptr();
        Self {
            tree: null_mut(),
            alloc_start,
            alloc: alloc_start,
        }
    }

    /// Add one RHS occurrence. Only a distinct key advances the allocation cursor.
    // Port of erl_bif_lists.c:813 (subtract_set_build), OTP-29.1.1.
    #[inline]
    fn insert(&mut self, key: Term) {
        let node = self.alloc;
        // SAFETY: the build stage reserves one slot per RHS cell and calls insert once
        // per cell. The cursor only advances after insertion, so this slot is unlinked.
        unsafe {
            (*node).key = key;
            (*node).count = 1;
            let existing = self.lookup_insert(node);
            if existing.is_null() {
                self.alloc = node.add(1);
            } else {
                (*existing).count += 1;
            }
        }
    }

    // Port of erl_rbtree.h:1056 (insert_aux__, lookup_insert), OTP-29.1.1.
    #[inline]
    unsafe fn lookup_insert(&mut self, node: *mut Node) -> *mut Node {
        // SAFETY: the candidate has its key set and is unlinked. Every reached node
        // is initialized in the same live array, with null for an absent link.
        unsafe {
            let key = (*node).key;
            (*node).parent = null_mut();
            (*node).left = null_mut();
            (*node).right = null_mut();

            if self.tree.is_null() {
                (*node).is_red = 0;
                self.tree = node;
                return null_mut();
            }

            let mut cursor = self.tree;
            loop {
                let comparison = subtract_term_cmp(key, (*cursor).key);
                if comparison == 0 {
                    return cursor;
                }
                if comparison < 0 {
                    let child = (*cursor).left;
                    if child.is_null() {
                        (*node).parent = cursor;
                        (*cursor).left = node;
                        break;
                    }
                    cursor = child;
                } else {
                    let child = (*cursor).right;
                    if child.is_null() {
                        (*node).parent = cursor;
                        (*cursor).right = node;
                        break;
                    }
                    cursor = child;
                }
            }

            (*node).is_red = 1;
            if (*cursor).is_red != 0 {
                self.insert_fixup(node);
            }
            null_mut()
        }
    }

    // Port of erl_rbtree.h:1252 (lookup), OTP-29.1.1.
    #[inline]
    fn lookup(&self, key: Term) -> *mut Node {
        let mut cursor = self.tree;
        // SAFETY: all non-null links reach initialized nodes in this set's allocation.
        unsafe {
            while !cursor.is_null() {
                let comparison = subtract_term_cmp(key, (*cursor).key);
                if comparison == 0 {
                    return cursor;
                }
                cursor = if comparison < 0 {
                    (*cursor).left
                } else {
                    (*cursor).right
                };
            }
        }
        null_mut()
    }

    // Port of erl_bif_lists.c:909 (subtract_set_finish), OTP-29.1.1.
    #[inline]
    unsafe fn consume(&mut self, node: *mut Node) {
        // SAFETY: the caller holds this set exclusively and selected a live node
        // with a positive count.
        unsafe {
            (*node).count -= 1;
            if (*node).count == 0 {
                self.delete(node);
            }
        }
    }

    // Port of erl_rbtree.h:565 (left_rotate__), OTP-29.1.1.
    #[inline]
    unsafe fn left_rotate(&mut self, x: *mut Node) {
        // SAFETY: x and its right child are live linked nodes. Optional links are
        // checked before use. The temporary deletion leaf is live during rotation.
        unsafe {
            let y = (*x).right;
            let left = (*y).left;
            (*x).right = left;
            if !left.is_null() {
                (*left).parent = x;
            }
            let parent = (*x).parent;
            (*y).parent = parent;
            if parent.is_null() {
                self.tree = y;
            } else if x == (*parent).left {
                (*parent).left = y;
            } else {
                (*parent).right = y;
            }
            (*y).left = x;
            (*x).parent = y;
        }
    }

    // Port of erl_rbtree.h:602 (right_rotate__), OTP-29.1.1.
    #[inline]
    unsafe fn right_rotate(&mut self, x: *mut Node) {
        // SAFETY: x and its left child are live linked nodes. Optional links are
        // checked before use. The temporary deletion leaf is live during rotation.
        unsafe {
            let y = (*x).left;
            let right = (*y).right;
            (*x).left = right;
            if !right.is_null() {
                (*right).parent = x;
            }
            let parent = (*x).parent;
            (*y).parent = parent;
            if parent.is_null() {
                self.tree = y;
            } else if x == (*parent).right {
                (*parent).right = y;
            } else {
                (*parent).left = y;
            }
            (*y).right = x;
            (*x).parent = y;
        }
    }

    // Port of erl_rbtree.h:939 (insert_fixup__), OTP-29.1.1.
    unsafe fn insert_fixup(&mut self, mut x: *mut Node) {
        // SAFETY: each iteration starts with a live red pair. Its parent cannot
        // be the black root, so a live grandparent and the rotation pivots exist.
        unsafe {
            loop {
                let mut parent = (*x).parent;
                let mut grandparent = (*parent).parent;
                if parent == (*grandparent).left {
                    let uncle = (*grandparent).right;
                    if !uncle.is_null() && (*uncle).is_red != 0 {
                        (*uncle).is_red = 0;
                        (*parent).is_red = 0;
                        (*grandparent).is_red = 1;
                        x = grandparent;
                    } else {
                        if x == (*parent).right {
                            x = parent;
                            self.left_rotate(x);
                            parent = (*x).parent;
                            grandparent = (*parent).parent;
                        }
                        (*parent).is_red = 0;
                        (*grandparent).is_red = 1;
                        self.right_rotate(grandparent);
                        break;
                    }
                } else {
                    let uncle = (*grandparent).left;
                    if !uncle.is_null() && (*uncle).is_red != 0 {
                        (*uncle).is_red = 0;
                        (*parent).is_red = 0;
                        (*grandparent).is_red = 1;
                        x = grandparent;
                    } else {
                        if x == (*parent).left {
                            x = parent;
                            self.right_rotate(x);
                            parent = (*x).parent;
                            grandparent = (*parent).parent;
                        }
                        (*parent).is_red = 0;
                        (*grandparent).is_red = 1;
                        self.left_rotate(grandparent);
                        break;
                    }
                }
                if x == self.tree || (*(*x).parent).is_red == 0 {
                    break;
                }
            }
            (*self.tree).is_red = 0;
        }
    }

    // Port of erl_rbtree.h:647 (replace__), OTP-29.1.1.
    #[inline]
    unsafe fn replace(&mut self, old: *mut Node, new: *mut Node) {
        // SAFETY: old is live and linked. new is its live, already-spliced successor.
        // The children and parent of old are used only when their links are non-null.
        unsafe {
            let parent = (*old).parent;
            if parent.is_null() {
                self.tree = new;
            } else if old == (*parent).left {
                (*parent).left = new;
            } else {
                (*parent).right = new;
            }
            let left = (*old).left;
            if !left.is_null() {
                (*left).parent = new;
            }
            let right = (*old).right;
            if !right.is_null() {
                (*right).parent = new;
            }
            (*new).is_red = (*old).is_red;
            (*new).parent = parent;
            (*new).right = right;
            (*new).left = left;
        }
    }

    // Port of erl_rbtree.h:705 (delete), OTP-29.1.1.
    unsafe fn delete(&mut self, z: *mut Node) {
        let mut null_x = MaybeUninit::<Node>::uninit();
        let null_x = null_x.as_mut_ptr();
        // SAFETY: z and all non-null links are live. If a black splice leaves no
        // child, null_x supplies its initialized links and color until it is unlinked
        // below. Fixup's sibling exists by equal black height before the splice.
        unsafe {
            (*null_x).parent = null_mut();
            (*null_x).left = null_mut();
            (*null_x).right = null_mut();

            let mut y = z;
            if !(*z).left.is_null() && !(*z).right.is_null() {
                y = (*z).right;
                while !(*y).left.is_null() {
                    y = (*y).left;
                }
            }
            let mut x = (*y).left;
            if x.is_null() {
                x = (*y).right;
            }
            let spliced_is_black = (*y).is_red == 0;
            let mut parent = (*y).parent;
            if !x.is_null() {
                (*x).parent = parent;
            } else if spliced_is_black {
                x = null_x;
                (*x).is_red = 0;
                (*x).parent = parent;
                (*y).left = x;
            }

            if parent.is_null() {
                self.tree = x;
            } else if y == (*parent).left {
                (*parent).left = x;
            } else {
                (*parent).right = x;
            }
            if y != z {
                self.replace(z, y);
            }

            if spliced_is_black {
                parent = (*x).parent;
                while (*x).is_red == 0 && !parent.is_null() {
                    if x == (*parent).left {
                        y = (*parent).right;
                        if (*y).is_red != 0 {
                            (*y).is_red = 0;
                            (*parent).is_red = 1;
                            self.left_rotate(parent);
                            parent = (*x).parent;
                            y = (*parent).right;
                        }
                        let left = (*y).left;
                        let right = (*y).right;
                        if (left.is_null() || (*left).is_red == 0)
                            && (right.is_null() || (*right).is_red == 0)
                        {
                            (*y).is_red = 1;
                            x = parent;
                            parent = (*x).parent;
                        } else {
                            if right.is_null() || (*right).is_red == 0 {
                                (*left).is_red = 0;
                                (*y).is_red = 1;
                                self.right_rotate(y);
                                parent = (*x).parent;
                                y = (*parent).right;
                            }
                            if !parent.is_null() && (*parent).is_red != 0 {
                                (*parent).is_red = 0;
                                (*y).is_red = 1;
                            }
                            (*(*y).right).is_red = 0;
                            self.left_rotate(parent);
                            x = self.tree;
                            break;
                        }
                    } else {
                        y = (*parent).left;
                        if (*y).is_red != 0 {
                            (*y).is_red = 0;
                            (*parent).is_red = 1;
                            self.right_rotate(parent);
                            parent = (*x).parent;
                            y = (*parent).left;
                        }
                        let left = (*y).left;
                        let right = (*y).right;
                        if (right.is_null() || (*right).is_red == 0)
                            && (left.is_null() || (*left).is_red == 0)
                        {
                            (*y).is_red = 1;
                            x = parent;
                            parent = (*x).parent;
                        } else {
                            if left.is_null() || (*left).is_red == 0 {
                                (*right).is_red = 0;
                                (*y).is_red = 1;
                                self.left_rotate(y);
                                parent = (*x).parent;
                                y = (*parent).left;
                            }
                            if !parent.is_null() && (*parent).is_red != 0 {
                                (*parent).is_red = 0;
                                (*y).is_red = 1;
                            }
                            (*(*y).left).is_red = 0;
                            self.right_rotate(parent);
                            x = self.tree;
                            break;
                        }
                    }
                }
                (*x).is_red = 0;

                parent = (*null_x).parent;
                if !parent.is_null() {
                    if (*parent).left == null_x {
                        (*parent).left = null_mut();
                    } else {
                        (*parent).right = null_mut();
                    }
                } else if self.tree == null_x {
                    self.tree = null_mut();
                }
            }
        }
    }
}

impl Drop for SubtractTree {
    // Port of erl_bif_lists.c:475 (subtract_ctx_dtor), OTP-29.1.1.
    fn drop(&mut self) {
        if let Some(base) = NonNull::new(self.alloc_start) {
            erts_free(ErtsAlcType::LIST_TRAP, base.cast());
        }
    }
}

// Port of erl_bif_lists.c:459 (subtract_term_cmp) and erl_utils.h:238 (erts_cmp), OTP-29.1.1.
// The tree only tests zero and sign, so it can use the full CMP_TERM result.
#[inline]
fn subtract_term_cmp(a: Term, b: Term) -> i64 {
    if let (Some(a), Some(b)) = (a.as_atom(), b.as_atom()) {
        return global_atoms().cmp_atoms(a, b) as i64;
    }
    if let (Some(a), Some(b)) = (a.as_small(), b.as_small()) {
        return a - b;
    }
    if let (Some(a), Some(b)) = (a.float_value(), b.float_value()) {
        return a.total_cmp(&b) as i64;
    }
    cmp_compound(a, b, true, false) as i64
}

/// Insert the RHS prefix that fits the remaining reductions.
// Port of erl_bif_lists.c:813 (subtract_set_build), OTP-29.1.1.
pub(super) fn subtract_set_build(p: &mut crate::CP<'_>, context: &SubtractContext) -> i32 {
    const INSERTIONS_PER_RED: usize = 16;
    let budget = INSERTIONS_PER_RED * bif_reds_left(p);
    let mut insertions = 0;
    context.u.with_set(|tree| {
        while insertions < budget
            && let Some(cell) = Cons::list_val(context.iterator.get())
        {
            let value = cell.head();
            let next = cell.tail();
            tree.insert(value);
            context.iterator.set(next);
            insertions += 1;
        }
    });
    bump_reds(p, (insertions / INSERTIONS_PER_RED) as i32);
    i32::from(context.iterator.get() == Term::NIL)
}

/// Retain unmatched LHS elements and splice the rest once the RHS is exhausted.
// Port of erl_bif_lists.c:869 (subtract_set_finish), OTP-29.1.1.
pub(super) fn subtract_set_finish(p: &mut crate::CP<'_>, context: &SubtractContext) -> i32 {
    const CHECKS_PER_RED: usize = 8;
    let budget = CHECKS_PER_RED * bif_reds_left(p);
    let mut checks = 0;
    context.u.with_set(|tree| {
        while checks < budget
            && let Some(cell) = Cons::list_val(context.iterator.get())
        {
            let value = cell.head();
            let next = cell.tail();
            let node = tree.lookup(value);
            if node.is_null() {
                subtract_add_to_result(p, context, value);
            } else {
                let remaining = context.rhs_remaining.get() - 1;
                context.rhs_remaining.set(remaining);
                if remaining == 0 {
                    set_result_cdr(context.result_cdr.get(), next);
                    bump_reds(p, (checks / CHECKS_PER_RED) as i32);
                    return 1;
                }
                // SAFETY: lookup found a live node and the set is borrowed exclusively.
                unsafe { tree.consume(node) };
            }
            context.iterator.set(next);
            context.lhs_remaining.set(context.lhs_remaining.get() - 1);
            checks += 1;
        }
        set_result_cdr(context.result_cdr.get(), Term::NIL);
        bump_reds(p, (checks / CHECKS_PER_RED) as i32);
        i32::from(!is_list(context.iterator.get()))
    })
}

/// `while (is_list(list) && alloc_top < alloc_end)` cons-reversal loop into young heap.
///
/// Contract: `[alloc_start, alloc_end)` is writable young-heap space with an even number of
/// words, and `list` and `tail` are live terms in the running process.
// Port of erts/emulator/beam/erl_bif_lists.c:1217-1224 (lists_reverse_onheap), OTP-29.1.1.
#[inline(always)]
pub(super) fn reverse_onheap_loop(
    alloc_start: *mut u64,
    alloc_end: *mut u64,
    mut list: Term,
    mut tail: Term,
) -> (*mut u64, Term, Term) {
    let mut alloc_top = alloc_start;
    while (list.tagged_word() & 2) == 0 && alloc_top < alloc_end {
        let pair = (list.tagged_word() - 1) as *const u64;
        // SAFETY: `list` is a live cons cell (`TAG_PRIMARY_LIST = 1`, bit 1 clear), so
        // `pair[0..2]` holds CAR/CDR; `alloc_top < alloc_end` reserves two words in the
        // process young heap.
        unsafe {
            let head = pair.read();
            let next = pair.add(1).read();
            alloc_top.write(head);
            alloc_top.add(1).write(tail.tagged_word());
            tail = crate::native_hooks::from_raw(alloc_top.wrapping_byte_add(1) as u64);
            list = crate::native_hooks::from_raw(next);
            alloc_top = alloc_top.add(2);
        }
    }
    (alloc_top, list, tail)
}

/// `while (cells_left != 0 && is_list(lookahead))` lookahead scan in `lists_reverse_alloc`.
// Port of erts/emulator/beam/erl_bif_lists.c:1161-1164 (lists_reverse_alloc), OTP-29.1.1.
#[inline(always)]
pub(super) fn reverse_lookahead_loop(mut lookahead: Term, mut cells_left: usize) -> (Term, usize) {
    while cells_left != 0 && (lookahead.tagged_word() & 2) == 0 {
        let pair = (lookahead.tagged_word() - 1) as *const u64;
        // SAFETY: `lookahead` is a live cons cell (`TAG_PRIMARY_LIST = 1`, bit 1 clear).
        lookahead = crate::native_hooks::from_raw(unsafe { pair.add(1).read() });
        cells_left -= 1;
    }
    (lookahead, cells_left)
}

/// `while (alloc_top < alloc_end)` cons-reversal loop into an exact `HAlloc` block.
///
/// Contract: `reverse_lookahead_loop` verified at least `(alloc_end - alloc_start) / 2` cons
/// cells starting at `list`, and `[alloc_start, alloc_end)` is writable space returned by `HAlloc`.
// Port of erts/emulator/beam/erl_bif_lists.c:1175-1184 (lists_reverse_alloc), OTP-29.1.1.
#[inline(always)]
pub(super) fn reverse_alloc_loop(
    alloc_start: *mut u64,
    alloc_end: *mut u64,
    mut list: Term,
    mut tail: Term,
) -> (Term, Term) {
    let mut alloc_top = alloc_start;
    while alloc_top < alloc_end {
        debug_assert!(is_list(list));
        let pair = (list.tagged_word() - 1) as *const u64;
        // SAFETY: the lookahead pass verified `list` has enough cons cells to fill
        // `[alloc_start, alloc_end)`, and `alloc_top < alloc_end` reserves two words.
        unsafe {
            let head = pair.read();
            let next = pair.add(1).read();
            alloc_top.write(head);
            alloc_top.add(1).write(tail.tagged_word());
            tail = crate::native_hooks::from_raw(alloc_top.wrapping_byte_add(1) as u64);
            list = crate::native_hooks::from_raw(next);
            alloc_top = alloc_top.add(2);
        }
        debug_assert!(is_list(list) || list == Term::NIL);
    }
    (list, tail)
}

#[cfg(test)]
mod subtract_tree_tests {
    use super::{Node, SubtractTree, Term, cmp_compound, null_mut};
    use similar_asserts::assert_eq;
    use std::cmp::Ordering;

    #[test]
    fn node_layout_matches_erts_subtract_tree() {
        assert_eq!(size_of::<Node>(), 48);
        assert_eq!(std::mem::offset_of!(Node, parent), 0);
        assert_eq!(std::mem::offset_of!(Node, left), 8);
        assert_eq!(std::mem::offset_of!(Node, right), 16);
        assert_eq!(std::mem::offset_of!(Node, is_red), 24);
        assert_eq!(std::mem::offset_of!(Node, key), 32);
        assert_eq!(std::mem::offset_of!(Node, count), 40);
    }

    fn assert_valid(tree: &SubtractTree) {
        fn walk(node: *mut Node, parent: *mut Node) -> (usize, usize) {
            if node.is_null() {
                return (1, 0);
            }
            // SAFETY: the live node and its non-null children belong to the array.
            unsafe {
                let current = &*node;
                assert_eq!(current.parent, parent);
                for (child, order) in [
                    (current.left, Ordering::Less),
                    (current.right, Ordering::Greater),
                ] {
                    if !child.is_null() {
                        assert!(current.is_red == 0 || (*child).is_red == 0);
                        assert_eq!(
                            cmp_compound((*child).key, current.key, true, false).cmp(&0),
                            order
                        );
                    }
                }
                let (left_black, left_nodes) = walk(current.left, node);
                let (right_black, right_nodes) = walk(current.right, node);
                assert_eq!(left_black, right_black);
                (
                    left_black + usize::from(current.is_red == 0),
                    left_nodes + right_nodes + 1,
                )
            }
        }

        if !tree.tree.is_null() {
            // SAFETY: the non-null root is live while the tree is borrowed.
            unsafe { assert_eq!((*tree.tree).is_red, 0) };
        }
        let (_, visited) = walk(tree.tree, null_mut());
        let slots = (tree.alloc.addr() - tree.alloc_start.addr()) / size_of::<Node>();
        assert!(visited <= slots);
    }

    #[test]
    fn insertion_and_deletion_preserve_tree_and_multiset_counts() {
        crate::nif_test_support::start_nif_test_scheduler();
        let repeated = Term::small(17).unwrap();
        let mut multiset = SubtractTree::with_capacity(3);
        multiset.insert(repeated);
        let first = multiset.lookup(repeated);
        multiset.insert(repeated);
        assert_eq!(multiset.lookup(repeated), first);
        multiset.insert(repeated);
        assert_eq!(multiset.lookup(repeated), first);
        assert_eq!(
            multiset.alloc.addr() - multiset.alloc_start.addr(),
            size_of::<Node>()
        );
        // SAFETY: first is the only selected node in the live multiset.
        unsafe {
            assert_eq!((*first).count, 3);
            multiset.consume(first);
            assert_eq!((*first).count, 2);
            multiset.consume(first);
            assert_eq!((*first).count, 1);
            multiset.consume(first);
        }
        assert!(multiset.tree.is_null());

        let mut tree = SubtractTree::with_capacity(256);
        let mut values = Vec::new();
        for step in 0..256 {
            let key = Term::small(((step * 73) % 257) as i64).unwrap();
            values.push(key);
            tree.insert(key);
            assert_valid(&tree);
        }
        for key in values {
            let node = tree.lookup(key);
            assert!(!node.is_null());
            // SAFETY: lookup found this live node in the tree being modified.
            unsafe {
                assert_eq!((*node).count, 1);
                tree.consume(node);
            }
            assert_valid(&tree);
        }
        assert!(tree.tree.is_null());
    }
}
