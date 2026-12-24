//! The red-black tree of monitor or link nodes a process keeps, its destroying walks and the
//! yielding walk state.
//!
//! Port of erts/emulator/beam/erl_rbtree.h as instantiated for monitors and links
//! (`mon_lnk_rbt_*`) and of the tree operations of erl_monitor_link.c, OTP-29.1.1.

use super::raw::{
    node_flags, node_key, set_black, set_color, set_left, set_node_flags, set_parent, set_red,
    set_right, tree_links,
};
use super::{
    ContainedNode, KeyOrder, MonLnkNode, MonLnkTreeYieldState, NodeHandle, NodePtr, RED, node_flag,
    raw,
};
use arinsal_term::Term;
use std::cmp::Ordering;
use std::marker::PhantomData;
use std::ptr::NonNull;

pub(super) fn parent(node: NodePtr) -> Option<NodePtr> {
    NonNull::new((tree_links(node).parent & !RED) as *mut MonLnkNode)
}

pub(super) fn left(node: NodePtr) -> Option<NodePtr> {
    tree_links(node).left
}

pub(super) fn right(node: NodePtr) -> Option<NodePtr> {
    tree_links(node).right
}

fn is_red(node: NodePtr) -> bool {
    tree_links(node).parent & RED != 0
}

fn is_black(node: Option<NodePtr>) -> bool {
    node.is_none_or(|node| !is_red(node))
}

pub(super) fn color(node: NodePtr) -> usize {
    tree_links(node).parent & RED
}

/// A red-black tree of monitor or link nodes (`ERTS_P_MONITORS`, `ERTS_P_LINKS`): the one
/// root pointer erts keeps in the process struct.
#[repr(transparent)]
pub struct MonLnkTree<H: NodeHandle> {
    pub(super) root: Option<NodePtr>,
    pub(super) _handles: PhantomData<H>,
}

impl<H: NodeHandle> MonLnkTree<H> {
    /// An empty tree, as a static element's `ERTS_P_LINKS` / `ERTS_P_MONITORS` is NULL.
    pub const fn new() -> Self {
        Self {
            root: None,
            _handles: PhantomData,
        }
    }
}

impl<H: NodeHandle> Default for MonLnkTree<H> {
    fn default() -> Self {
        Self::new()
    }
}

impl<H: NodeHandle> Drop for MonLnkTree<H> {
    fn drop(&mut self) {
        for handle in self.drain() {
            drop(handle);
        }
    }
}

impl<H: NodeHandle> MonLnkTree<H> {
    pub fn is_empty(&self) -> bool {
        self.root.is_none()
    }

    /// `ERTS_RBT_HDBG_CHECK_TREE__`: a no-op unless built with `rbt-hard-debug`
    /// (`ERTS_RBT_HARD_DEBUG`).
    #[inline(always)]
    fn hdbg_check_tree(&self, _n: Option<NodePtr>) {
        #[cfg(feature = "rbt-hard-debug")]
        self.hdbg_check_tree_hard(_n);
    }

    /// `hdbg_check_tree`: parent links, key order, no red node with a red child and one black
    /// depth on every path; `n`, when given, is in the tree.
    // Port of erts/emulator/beam/erl_rbtree.h:1809 (`hdbg_check_tree`), OTP-29.1.1.
    #[cfg(feature = "rbt-hard-debug")]
    fn hdbg_check_tree_hard(&self, mut n: Option<NodePtr>) {
        let not_gt = |a: NodePtr, b: NodePtr| {
            H::Order::compare(node_key(a), node_key(b)) != Ordering::Greater
        };
        let Some(root) = self.root else {
            assert!(n.is_none());
            return;
        };
        assert!(parent(root).is_none());
        let mut black_depth = None;
        let mut no_black = 0usize;
        let mut x = root;
        loop {
            loop {
                loop {
                    if Some(x) == n {
                        n = None;
                    }
                    if is_red(x) {
                        assert!(right(x).is_none_or(|c| !is_red(c)));
                        assert!(left(x).is_none_or(|c| !is_red(c)));
                    } else {
                        no_black += 1;
                    }
                    let Some(c) = left(x) else { break };
                    assert_eq!(parent(c), Some(x));
                    assert!(not_gt(c, x));
                    x = c;
                }
                let Some(c) = right(x) else {
                    assert_eq!(*black_depth.get_or_insert(no_black), no_black);
                    break;
                };
                assert_eq!(parent(c), Some(x));
                assert!(not_gt(x, c));
                x = c;
            }
            loop {
                let p = parent(x);
                if !is_red(x) {
                    no_black -= 1;
                }
                let Some(p) = p else {
                    assert_eq!(root, x);
                    assert_eq!(no_black, 0);
                    assert!(n.is_none());
                    return;
                };
                assert!(Some(x) == left(p) || Some(x) == right(p));
                if let Some(c) = right(p)
                    && c != x
                {
                    assert_eq!(left(p), Some(x));
                    assert!(not_gt(x, c));
                    x = c;
                    break;
                }
                x = p;
            }
        }
    }

    /// `mon_lnk_rbt_lookup`.
    // Port of erts/emulator/beam/erl_rbtree.h:1252 (`mon_lnk_rbt_lookup`), OTP-29.1.1.
    #[inline]
    pub(super) fn lookup_node(&self, key: Term) -> Option<NodePtr> {
        let mut x = self.root?;
        loop {
            match H::Order::compare(key, node_key(x)) {
                Ordering::Equal => return Some(x),
                Ordering::Less => x = left(x)?,
                Ordering::Greater => x = right(x)?,
            }
        }
    }

    /// `ml_rbt_lookup_create`: find the key or create a node at its vacant child.
    // Port of erts/emulator/beam/erl_monitor_link.c (ml_rbt_lookup_create) and
    // erl_rbtree.h (lookup_create), OTP-29.1.1.
    #[inline]
    pub(super) fn lookup_create_node(
        &mut self,
        key: Term,
        create: impl FnOnce() -> H,
    ) -> (NodePtr, bool) {
        let edge = self.root.map(|root| {
            let mut current = root;
            loop {
                let order = H::Order::compare(key, node_key(current));
                let child = match order {
                    Ordering::Equal => break (current, order),
                    Ordering::Less => left(current),
                    Ordering::Greater => right(current),
                };
                let Some(child) = child else {
                    break (current, order);
                };
                current = child;
            }
        });
        if let Some((node, Ordering::Equal)) = edge {
            self.hdbg_check_tree(None);
            return (node, false);
        }

        let node = create().into_node();
        debug_assert!(H::Order::compare(key, node_key(node)) == Ordering::Equal);
        debug_assert_eq!(node_flags(node) & node_flag::IN_TABLE, 0);
        raw::init_tree_links(node);
        if let Some((parent, order)) = edge {
            set_parent(node, Some(parent));
            if order == Ordering::Less {
                set_left(parent, Some(node));
            } else {
                set_right(parent, Some(node));
            }
            set_red(node);
            if is_red(parent) {
                self.insert_fixup(node);
            }
        } else {
            set_black(node);
            self.root = Some(node);
        }
        self.hdbg_check_tree(Some(node));
        set_node_flags(node, node_flags(node) | node_flag::IN_TABLE);
        (node, true)
    }

    /// `left_rotate__`.
    // Port of erts/emulator/beam/erl_rbtree.h:565 (`left_rotate__`), OTP-29.1.1.
    #[inline]
    fn left_rotate(&mut self, x: NodePtr) {
        let y = right(x).expect("left rotation needs a right child");
        let l = left(y);
        set_right(x, l);
        if let Some(l) = l {
            set_parent(l, Some(x));
        }
        let p = parent(x);
        set_parent(y, p);
        match p {
            None => self.root = Some(y),
            Some(p) if left(p) == Some(x) => set_left(p, Some(y)),
            Some(p) => set_right(p, Some(y)),
        }
        set_left(y, Some(x));
        set_parent(x, Some(y));
    }

    /// `right_rotate__`.
    // Port of erts/emulator/beam/erl_rbtree.h:602 (`right_rotate__`), OTP-29.1.1.
    #[inline]
    fn right_rotate(&mut self, x: NodePtr) {
        let y = left(x).expect("right rotation needs a left child");
        let r = right(y);
        set_left(x, r);
        if let Some(r) = r {
            set_parent(r, Some(x));
        }
        let p = parent(x);
        set_parent(y, p);
        match p {
            None => self.root = Some(y),
            Some(p) if right(p) == Some(x) => set_right(p, Some(y)),
            Some(p) => set_left(p, Some(y)),
        }
        set_right(y, Some(x));
        set_parent(x, Some(y));
    }

    /// `replace__`: put `y` where `x` is.
    // Port of erts/emulator/beam/erl_rbtree.h:647 (`replace__`), OTP-29.1.1.
    #[inline]
    pub(super) fn replace_node(&mut self, x: NodePtr, y: NodePtr) {
        let p = parent(x);
        match p {
            None => self.root = Some(y),
            Some(p) if left(p) == Some(x) => set_left(p, Some(y)),
            Some(p) => set_right(p, Some(y)),
        }
        let l = left(x);
        if let Some(l) = l {
            set_parent(l, Some(y));
        }
        let r = right(x);
        if let Some(r) = r {
            set_parent(r, Some(y));
        }
        set_color(y, color(x));
        set_parent(y, p);
        set_right(y, r);
        set_left(y, l);
    }

    /// `insert_fixup__`.
    // Port of erts/emulator/beam/erl_rbtree.h:939 (`insert_fixup__`), OTP-29.1.1.
    #[inline]
    fn insert_fixup(&mut self, n: NodePtr) {
        let mut x = n;
        loop {
            let mut p = parent(x).expect("red node has a parent");
            let mut pp = parent(p).expect("red parent has a parent");
            if Some(p) == left(pp) {
                let y = right(pp);
                if let Some(y) = y.filter(|y| is_red(*y)) {
                    set_black(y);
                    set_black(p);
                    set_red(pp);
                    x = pp;
                } else {
                    if Some(x) == right(p) {
                        x = p;
                        self.left_rotate(x);
                        p = parent(x).expect("rotated node has a parent");
                        pp = parent(p).expect("rotated parent has a parent");
                    }
                    set_black(p);
                    set_red(pp);
                    self.right_rotate(pp);
                    break;
                }
            } else {
                let y = left(pp);
                if let Some(y) = y.filter(|y| is_red(*y)) {
                    set_black(y);
                    set_black(p);
                    set_red(pp);
                    x = pp;
                } else {
                    if Some(x) == left(p) {
                        x = p;
                        self.right_rotate(x);
                        p = parent(x).expect("rotated node has a parent");
                        pp = parent(p).expect("rotated parent has a parent");
                    }
                    set_black(p);
                    set_red(pp);
                    self.left_rotate(pp);
                    break;
                }
            }
            if Some(x) == self.root || parent(x).is_none_or(|p| !is_red(p)) {
                break;
            }
        }
        set_black(self.root.expect("tree has a root"));
    }

    /// `insert_aux__`: insert `n`, or with `lookup` return the node already holding its key.
    // Port of erts/emulator/beam/erl_rbtree.h:1056 (`mon_lnk_rbt_insert_aux__`), OTP-29.1.1.
    #[inline]
    fn insert_aux(&mut self, n: NodePtr, lookup: bool) -> Option<NodePtr> {
        let key = node_key(n);
        raw::init_tree_links(n);
        let Some(mut x) = self.root else {
            set_black(n);
            self.root = Some(n);
            self.hdbg_check_tree(Some(n));
            return None;
        };
        let p = loop {
            let order = H::Order::compare(key, node_key(x));
            if lookup && order == Ordering::Equal {
                self.hdbg_check_tree(None);
                return Some(x);
            }
            if order == Ordering::Less {
                match left(x) {
                    Some(child) => x = child,
                    None => {
                        set_parent(n, Some(x));
                        set_left(x, Some(n));
                        break x;
                    }
                }
            } else {
                match right(x) {
                    Some(child) => x = child,
                    None => {
                        set_parent(n, Some(x));
                        set_right(x, Some(n));
                        break x;
                    }
                }
            }
        };
        set_red(n);
        if is_red(p) {
            self.insert_fixup(n);
        }
        self.hdbg_check_tree(Some(n));
        None
    }

    /// `ml_rbt_insert`: the key must not be in the tree.
    // Port of erts/emulator/beam/erl_monitor_link.c:329 (`ml_rbt_insert`), OTP-29.1.1.
    pub fn insert(&mut self, handle: H) {
        let node = handle.into_node();
        debug_assert_eq!(node_flags(node) & node_flag::IN_TABLE, 0);
        debug_assert!(self.lookup_node(node_key(node)).is_none());
        self.insert_aux(node, false);
        set_node_flags(node, node_flags(node) | node_flag::IN_TABLE);
    }

    /// `ml_rbt_lookup_insert`: insert unless the key is present; then the handle comes back.
    pub fn lookup_insert(&mut self, handle: H) -> Result<(), H> {
        let node = handle.into_node();
        debug_assert_eq!(node_flags(node) & node_flag::IN_TABLE, 0);
        match self.insert_aux(node, true) {
            None => {
                set_node_flags(node, node_flags(node) | node_flag::IN_TABLE);
                Ok(())
            }
            Some(_) => Err(H::from_node(ContainedNode {
                node,
                _handle: PhantomData,
            })),
        }
    }

    /// `mon_lnk_rbt_delete`.
    #[inline]
    pub(super) fn delete_node(&mut self, z: NodePtr) {
        self.hdbg_check_tree(Some(z));
        // `null_x` gets the fixup started when a node without children is spliced out.
        // Port of erts/emulator/beam/erl_monitor_link.c:354 (`ml_rbt_delete`) and
        // erl_rbtree.h:705 (`mon_lnk_rbt_delete`): only the tree
        // links of the temporary node are initialized, as `ERTS_RBT_INIT_EMPTY_TNODE` does.
        let mut null_x = raw::EmptyTreeNode::new();
        let null_node = null_x.node_ptr();
        let y = if left(z).is_none() || right(z).is_none() {
            z
        } else {
            let mut y = right(z).expect("checked right child");
            while let Some(t) = left(y) {
                y = t;
            }
            y
        };
        let mut x = left(y);
        if x.is_none() {
            x = right(y);
        }
        let spliced_is_black = !is_red(y);
        let mut p = parent(y);
        if let Some(x) = x {
            set_parent(x, p);
        } else if spliced_is_black {
            x = Some(null_node);
            set_black(null_node);
            set_parent(null_node, p);
            set_left(y, x);
        }
        match p {
            None => self.root = x,
            Some(p) if Some(y) == left(p) => set_left(p, x),
            Some(p) => set_right(p, x),
        }
        if y != z {
            self.replace_node(z, y);
        }
        if spliced_is_black {
            let mut x = x.expect("a black splice leaves x or null_x");
            p = parent(x);
            while !is_red(x) {
                let Some(mut pn) = p else { break };
                if Some(x) == left(pn) {
                    let mut y = right(pn).expect("sibling exists");
                    if is_red(y) {
                        set_black(y);
                        set_red(pn);
                        self.left_rotate(pn);
                        pn = parent(x).expect("parent after rotation");
                        y = right(pn).expect("sibling after rotation");
                    }
                    let l = left(y);
                    let r = right(y);
                    if is_black(l) && is_black(r) {
                        set_red(y);
                        x = pn;
                        p = parent(x);
                    } else {
                        if is_black(r) {
                            set_black(l.expect("red left child"));
                            set_red(y);
                            self.right_rotate(y);
                            pn = parent(x).expect("parent after rotation");
                            y = right(pn).expect("sibling after rotation");
                        }
                        if is_red(pn) {
                            set_black(pn);
                            set_red(y);
                        }
                        set_black(right(y).expect("red right child"));
                        self.left_rotate(pn);
                        x = self.root.expect("tree has a root");
                        break;
                    }
                } else {
                    let mut y = left(pn).expect("sibling exists");
                    if is_red(y) {
                        set_black(y);
                        set_red(pn);
                        self.right_rotate(pn);
                        pn = parent(x).expect("parent after rotation");
                        y = left(pn).expect("sibling after rotation");
                    }
                    let l = left(y);
                    let r = right(y);
                    if is_black(r) && is_black(l) {
                        set_red(y);
                        x = pn;
                        p = parent(x);
                    } else {
                        if is_black(l) {
                            set_black(r.expect("red right child"));
                            set_red(y);
                            self.left_rotate(y);
                            pn = parent(x).expect("parent after rotation");
                            y = left(pn).expect("sibling after rotation");
                        }
                        if is_red(pn) {
                            set_black(pn);
                            set_red(y);
                        }
                        set_black(left(y).expect("red left child"));
                        self.right_rotate(pn);
                        x = self.root.expect("tree has a root");
                        break;
                    }
                }
            }
            // Port of erts/emulator/beam/erl_rbtree.h:902 (`ERTS_RBT_SET_BLACK(x)`): skip the
            // write when `x` is already black (including `null_node`) so LLVM does not narrow
            // `parent &= !1` to a 1-byte `andb` directly ahead of the 8-byte `parent(null_node)`
            // load below (which otherwise triggers an x86 store-to-load forwarding stall).
            if is_red(x) {
                set_black(x);
            }
            match parent(null_node) {
                Some(p) => {
                    if left(p) == Some(null_node) {
                        set_left(p, None);
                    } else {
                        set_right(p, None);
                    }
                }
                None => {
                    if self.root == Some(null_node) {
                        self.root = None;
                    }
                }
            }
        }
        self.hdbg_check_tree(None);
    }

    /// `erts_monitor_tree_delete` / `erts_link_tree_delete` of the node with `key`.
    pub fn remove(&mut self, key: Term) -> Option<H> {
        let node = self.lookup_node(key)?;
        self.delete_node(node);
        set_node_flags(node, node_flags(node) & !node_flag::IN_TABLE);
        Some(H::from_node(ContainedNode {
            node,
            _handle: PhantomData,
        }))
    }

    /// Port of erts/emulator/beam/erl_monitor_link.c (`erts_monitor_tree_lookup`,
    /// `erts_monitor_tree_delete`), OTP-29.1.1: delete the node found by the reference lookup.
    pub fn remove_if(
        &mut self,
        key: Term,
        predicate: impl FnOnce(u32) -> bool,
    ) -> Result<Option<H>, u32> {
        let Some(node) = self.lookup_node(key) else {
            return Ok(None);
        };
        let flags = node_flags(node);
        if !predicate(flags) {
            return Err(flags);
        }
        self.delete_node(node);
        set_node_flags(node, node_flags(node) & !node_flag::IN_TABLE);
        Ok(Some(H::from_node(ContainedNode {
            node,
            _handle: PhantomData,
        })))
    }

    /// Walk the tree in erts' postorder without first materializing its node pointers.
    // Port of erts/emulator/beam/erl_monitor_link.c:1353 (`erts_link_tree_foreach`), OTP-29.1.1.
    pub(super) fn iter_nodes(&self) -> impl Iterator<Item = NodePtr> {
        let mut node = self.root.map(first_postorder);
        std::iter::from_fn(move || {
            let current = node?;
            node = next_postorder(current);
            Some(current)
        })
    }

    /// `erts_link_tree_foreach_delete_yielding` / `erts_monitor_tree_foreach_delete_yielding`:
    /// detach the tree and delete its nodes on `reds`, keeping a yielded walk in `yspp`.
    /// Returns 0 to yield, else the reductions left (an empty tree returns `reds` as it was).
    // Port of erts/emulator/beam/erl_monitor_link.c (erts_link_tree_foreach_delete_yielding,
    // erts_monitor_tree_foreach_delete_yielding), OTP-29.1.1.
    pub fn foreach_delete_yielding(
        &mut self,
        yspp: &mut Option<MonLnkTreeYieldState<H>>,
        reds: isize,
        mut f: impl FnMut(H, isize) -> isize,
    ) -> isize {
        tree_foreach_delete_yielding(
            &mut self.root,
            |root| root,
            yspp,
            reds,
            |handle, _, reds| f(handle, reds),
        )
    }

    /// The same walk of a tree that is a member of the callback's argument, as
    /// `(&arg->root, func, arg, ...)` in C: the first call reads and clears the member root
    /// before `f` gets `arg`.
    // Port of erts/emulator/beam/erl_monitor_link.c (ml_rbt_foreach_delete_yielding),
    // OTP-29.1.1.
    pub fn foreach_delete_yielding_member<A>(
        arg: &mut A,
        root: impl FnOnce(&mut A) -> &mut Self,
        yspp: &mut Option<MonLnkTreeYieldState<H>>,
        reds: isize,
        f: impl FnMut(H, &mut A, isize) -> isize,
    ) -> isize
    where
        H: 'static,
    {
        tree_foreach_delete_yielding(arg, |arg| &mut root(arg).root, yspp, reds, f)
    }

    /// `erts_monitor_tree_foreach_delete` / `erts_link_tree_foreach_delete`: empty the tree,
    /// handing out its nodes in foreach order.
    // Port of erts/emulator/beam/erl_monitor_link.c (mon_lnk_rbt_foreach_delete), OTP-29.1.1:
    // the tree is detached and walked in place; the next node is found before the current one
    // is handed out, so the caller may release it.
    pub fn drain(&mut self) -> TreeDrain<H> {
        TreeDrain {
            next: self.root.take().map(first_postorder),
            _handles: PhantomData,
        }
    }
}

pub(super) fn first_postorder(mut node: NodePtr) -> NodePtr {
    loop {
        while let Some(child) = left(node) {
            node = child;
        }
        match right(node) {
            Some(child) => node = child,
            None => return node,
        }
    }
}

pub(super) fn next_postorder(node: NodePtr) -> Option<NodePtr> {
    let parent = parent(node)?;
    match right(parent).filter(|child| *child != node) {
        Some(child) => Some(first_postorder(child)),
        None => Some(parent),
    }
}

/// The nodes of a detached tree in foreach order ([`MonLnkTree::drain`]). Nodes not taken
/// when it is dropped are released as their handles.
pub struct TreeDrain<H: NodeHandle> {
    next: Option<NodePtr>,
    _handles: PhantomData<H>,
}

impl<H: NodeHandle> Iterator for TreeDrain<H> {
    type Item = H;

    fn next(&mut self) -> Option<H> {
        let node = self.next?;
        self.next = next_postorder(node);
        set_node_flags(node, node_flags(node) & !node_flag::IN_TABLE);
        Some(H::from_node(ContainedNode {
            node,
            _handle: PhantomData,
        }))
    }
}

impl<H: NodeHandle> Drop for TreeDrain<H> {
    fn drop(&mut self) {
        for _ in self.by_ref() {}
    }
}

// Port of erts/emulator/beam/erl_monitor_link.c (ml_rbt_foreach_delete_yielding), OTP-29.1.1.
pub(super) fn tree_foreach_delete_yielding<H: NodeHandle, A: ?Sized>(
    arg: &mut A,
    root: impl FnOnce(&mut A) -> &mut Option<NodePtr>,
    cursor: &mut Option<MonLnkTreeYieldState<H>>,
    reds: isize,
    mut func: impl FnMut(H, &mut A, isize) -> isize,
) -> isize {
    let root = root(arg);
    let mut first = TreeDeleteYieldState {
        root: *root,
        node: None,
        up: 0,
        _handles: PhantomData,
    };
    let state = match cursor {
        Some(cursor) => cursor.state_mut(),
        None => {
            *root = None;
            &mut first
        }
    };
    let remaining = state.foreach_destroy_yielding(reds, |handle, reds| func(handle, arg, reds));
    if remaining > 0 {
        *cursor = None;
    } else if cursor.is_none() {
        *cursor = Some(MonLnkTreeYieldState::new(first));
    }
    remaining
}

impl<H: NodeHandle> TreeDeleteYieldState<H> {
    /// The nodes a yielded destroying walk has not reached, in the order it will reach them,
    /// leaving the walk where it is.
    pub(super) fn remaining(&self) -> impl Iterator<Item = NodePtr> + '_ {
        std::iter::successors(
            self.node.or_else(|| self.root.map(first_postorder)),
            |node| next_postorder(*node),
        )
    }
}

/// `ErtsMonLnkYieldState`, with the root and `rbt_ystate` restart position.
#[repr(C)]
pub(super) struct TreeDeleteYieldState<H: NodeHandle> {
    root: Option<NodePtr>,
    node: Option<NodePtr>,
    up: i32,
    _handles: PhantomData<H>,
}

impl<H: NodeHandle> TreeDeleteYieldState<H> {
    // Port of erts/emulator/beam/erl_rbtree.h (foreach_unordered__, destroying and yielding):
    // the budget is checked before each node except the one a yielded walk resumes at.
    fn foreach_destroy_yielding(
        &mut self,
        mut reds: isize,
        mut f: impl FnMut(H, isize) -> isize,
    ) -> isize {
        let (mut node, mut restart_up) = match self.node {
            Some(node) => {
                debug_assert_eq!(self.up, 1);
                (node, true)
            }
            None => {
                let Some(root) = self.root else { return reds };
                (first_postorder(root), false)
            }
        };
        loop {
            if !restart_up && reds <= 0 {
                self.node = Some(node);
                self.up = 1;
                return 0;
            }
            restart_up = false;
            let next = next_postorder(node);
            // Record the restart before handing ownership of this node to the callback.
            self.node = next;
            self.up = i32::from(next.is_some());
            if next.is_none() {
                self.root = None;
            }
            set_node_flags(node, node_flags(node) & !node_flag::IN_TABLE);
            let handle = H::from_node(ContainedNode {
                node,
                _handle: PhantomData,
            });
            reds -= f(handle, reds);
            let Some(next) = next else {
                return reds.max(1);
            };
            node = next;
        }
    }
}
