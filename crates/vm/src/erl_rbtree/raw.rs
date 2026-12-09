//! Port of erts/emulator/beam/erl_rbtree.h, OTP-29.1.1.

use std::cmp::Ordering;
use std::mem::MaybeUninit;
use std::ptr;

/// Intrusive links and color, using the node and flag types of this instantiation.
#[repr(C)]
pub(crate) struct Links<T, C> {
    parent: *mut T,
    left: *mut T,
    right: *mut T,
    is_red: C,
}

impl<T, C: From<bool>> Links<T, C> {
    /// `ERTS_RBT_INIT_EMPTY_TNODE`.
    pub(crate) fn empty() -> Self {
        Self {
            parent: ptr::null_mut(),
            left: ptr::null_mut(),
            right: ptr::null_mut(),
            is_red: false.into(),
        }
    }
}

/// The `x` and `up` fields of `ERTS_RBT_YIELD_STATE_T__`.
pub(crate) struct YieldState<T> {
    node: *mut T,
    up: bool,
}

impl<T> Default for YieldState<T> {
    fn default() -> Self {
        Self {
            node: ptr::null_mut(),
            up: false,
        }
    }
}

/// One `erl_rbtree.h` instantiation: `OFFSET` identifies the fields named by its macros.
pub(crate) struct Rbt<T, C, const OFFSET: usize> {
    pub(crate) root: *mut T,
    color: std::marker::PhantomData<C>,
}

impl<T, C, const OFFSET: usize> Default for Rbt<T, C, OFFSET> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T, C, const OFFSET: usize> Rbt<T, C, OFFSET> {
    /// An empty tree root.
    pub(crate) const fn new() -> Self {
        Self {
            root: ptr::null_mut(),
            color: std::marker::PhantomData,
        }
    }
}

impl<T, C: Copy + From<bool> + Into<i32>, const OFFSET: usize> Rbt<T, C, OFFSET> {
    fn links(node: *mut T) -> *mut Links<T, C> {
        node.wrapping_byte_add(OFFSET).cast()
    }

    fn parent(node: *mut T) -> *mut T {
        // SAFETY: this tree uses only live nodes and a sentinel with initialized links.
        unsafe { (*Self::links(node)).parent }
    }

    fn left(node: *mut T) -> *mut T {
        // SAFETY: this tree uses only live nodes and a sentinel with initialized links.
        unsafe { (*Self::links(node)).left }
    }

    fn right(node: *mut T) -> *mut T {
        // SAFETY: this tree uses only live nodes and a sentinel with initialized links.
        unsafe { (*Self::links(node)).right }
    }

    fn is_red(node: *mut T) -> bool {
        !node.is_null() && {
            // SAFETY: a non-null node has initialized intrusive links.
            unsafe { (*Self::links(node)).is_red.into() != 0 }
        }
    }

    fn set_parent(node: *mut T, parent: *mut T) {
        // SAFETY: tree mutation has exclusive access to this node's initialized links.
        unsafe { (*Self::links(node)).parent = parent };
    }

    fn set_left(node: *mut T, child: *mut T) {
        // SAFETY: tree mutation has exclusive access to this node's initialized links.
        unsafe { (*Self::links(node)).left = child };
    }

    fn set_right(node: *mut T, child: *mut T) {
        // SAFETY: tree mutation has exclusive access to this node's initialized links.
        unsafe { (*Self::links(node)).right = child };
    }

    fn set_red(node: *mut T, red: bool) {
        // SAFETY: tree mutation has exclusive access to this node's initialized links.
        unsafe { (*Self::links(node)).is_red = red.into() };
    }

    /// Lookup by the instantiation's key comparator.
    // Port of erts/emulator/beam/erl_rbtree.h (lookup), OTP-29.1.1.
    // SAFETY: the owner keeps all linked nodes live and excludes mutations during lookup.
    pub(crate) unsafe fn lookup(&self, mut compare: impl FnMut(*mut T) -> Ordering) -> *mut T {
        let mut node = self.root;
        while !node.is_null() {
            match compare(node) {
                Ordering::Equal => return node,
                Ordering::Less => node = Self::left(node),
                Ordering::Greater => node = Self::right(node),
            }
        }
        node
    }

    /// Insert a detached node, optionally returning an existing node with the same key.
    // Port of erts/emulator/beam/erl_rbtree.h (insert_aux__), OTP-29.1.1.
    // SAFETY: the owner has exclusive access to the live tree and to the fresh node.
    pub(crate) unsafe fn insert(
        &mut self,
        node: *mut T,
        lookup: bool,
        mut compare: impl FnMut(*mut T) -> Ordering,
    ) -> *mut T {
        // SAFETY: the newly allocated node is detached, writable and not aliased.
        unsafe { Self::links(node).write(Links::empty()) };
        if self.root.is_null() {
            self.root = node;
            return ptr::null_mut();
        }

        let mut x = self.root;
        loop {
            match compare(x) {
                Ordering::Equal if lookup => return x,
                Ordering::Less => {
                    let child = Self::left(x);
                    if child.is_null() {
                        Self::set_left(x, node);
                        break;
                    }
                    x = child;
                }
                Ordering::Greater | Ordering::Equal => {
                    let child = Self::right(x);
                    if child.is_null() {
                        Self::set_right(x, node);
                        break;
                    }
                    x = child;
                }
            }
        }
        Self::set_parent(node, x);
        Self::set_red(node, true);
        if Self::is_red(x) {
            self.insert_fixup(node);
        }
        ptr::null_mut()
    }

    // Port of erts/emulator/beam/erl_rbtree.h (left_rotate__), OTP-29.1.1.
    fn rotate_left(&mut self, x: *mut T) {
        let y = Self::right(x);
        let l = Self::left(y);
        Self::set_right(x, l);
        if !l.is_null() {
            Self::set_parent(l, x);
        }
        let p = Self::parent(x);
        Self::set_parent(y, p);
        if p.is_null() {
            self.root = y;
        } else if x == Self::left(p) {
            Self::set_left(p, y);
        } else {
            Self::set_right(p, y);
        }
        Self::set_left(y, x);
        Self::set_parent(x, y);
    }

    // Port of erts/emulator/beam/erl_rbtree.h (right_rotate__), OTP-29.1.1.
    fn rotate_right(&mut self, x: *mut T) {
        let y = Self::left(x);
        let r = Self::right(y);
        Self::set_left(x, r);
        if !r.is_null() {
            Self::set_parent(r, x);
        }
        let p = Self::parent(x);
        Self::set_parent(y, p);
        if p.is_null() {
            self.root = y;
        } else if x == Self::right(p) {
            Self::set_right(p, y);
        } else {
            Self::set_left(p, y);
        }
        Self::set_right(y, x);
        Self::set_parent(x, y);
    }

    /// Replace `x` at its current position with detached `y`.
    // Port of erts/emulator/beam/erl_rbtree.h (replace__), OTP-29.1.1.
    // SAFETY: `x` is linked, and both nodes' links may be exclusively modified.
    pub(crate) unsafe fn replace(&mut self, x: *mut T, y: *mut T) {
        let p = Self::parent(x);
        if p.is_null() {
            self.root = y;
        } else if x == Self::left(p) {
            Self::set_left(p, y);
        } else {
            Self::set_right(p, y);
        }
        let l = Self::left(x);
        if !l.is_null() {
            Self::set_parent(l, y);
        }
        let r = Self::right(x);
        if !r.is_null() {
            Self::set_parent(r, y);
        }
        Self::set_red(y, Self::is_red(x));
        Self::set_parent(y, p);
        Self::set_right(y, r);
        Self::set_left(y, l);
    }

    // Port of erts/emulator/beam/erl_rbtree.h (insert_fixup__), OTP-29.1.1.
    fn insert_fixup(&mut self, mut x: *mut T) {
        loop {
            let mut p = Self::parent(x);
            let mut pp = Self::parent(p);
            if p == Self::left(pp) {
                let y = Self::right(pp);
                if Self::is_red(y) {
                    Self::set_red(y, false);
                    Self::set_red(p, false);
                    Self::set_red(pp, true);
                    x = pp;
                } else {
                    if x == Self::right(p) {
                        x = p;
                        self.rotate_left(x);
                        p = Self::parent(x);
                        pp = Self::parent(p);
                    }
                    Self::set_red(p, false);
                    Self::set_red(pp, true);
                    self.rotate_right(pp);
                    break;
                }
            } else {
                let y = Self::left(pp);
                if Self::is_red(y) {
                    Self::set_red(y, false);
                    Self::set_red(p, false);
                    Self::set_red(pp, true);
                    x = pp;
                } else {
                    if x == Self::left(p) {
                        x = p;
                        self.rotate_right(x);
                        p = Self::parent(x);
                        pp = Self::parent(p);
                    }
                    Self::set_red(p, false);
                    Self::set_red(pp, true);
                    self.rotate_left(pp);
                    break;
                }
            }
            if x == self.root || !Self::is_red(Self::parent(x)) {
                break;
            }
        }
        Self::set_red(self.root, false);
    }

    /// Splice the node or its successor, then restore black height using `null_x` if needed.
    // Port of erts/emulator/beam/erl_rbtree.h (delete), OTP-29.1.1.
    // SAFETY: `z` is linked in this exclusively borrowed tree.
    pub(crate) unsafe fn delete(&mut self, z: *mut T) {
        let mut null_x_storage = MaybeUninit::<T>::uninit();
        let null_x = null_x_storage.as_mut_ptr();
        // SAFETY: fixup only reads the stack sentinel's link fields, initialized here.
        unsafe { Self::links(null_x).write(Links::empty()) };

        let mut y = if Self::left(z).is_null() || Self::right(z).is_null() {
            z
        } else {
            let mut next = Self::right(z);
            while !Self::left(next).is_null() {
                next = Self::left(next);
            }
            next
        };
        let mut x = Self::left(y);
        if x.is_null() {
            x = Self::right(y);
        }
        let spliced_is_black = !Self::is_red(y);
        let mut p = Self::parent(y);
        if !x.is_null() {
            Self::set_parent(x, p);
        } else if spliced_is_black {
            x = null_x;
            Self::set_red(x, false);
            Self::set_parent(x, p);
            Self::set_left(y, x);
        }

        if p.is_null() {
            self.root = x;
        } else if y == Self::left(p) {
            Self::set_left(p, x);
        } else {
            Self::set_right(p, x);
        }
        if y != z {
            // SAFETY: z remains linked and y was just spliced from this tree.
            unsafe { self.replace(z, y) };
        }

        if spliced_is_black {
            p = Self::parent(x);
            while !Self::is_red(x) && !p.is_null() {
                if x == Self::left(p) {
                    y = Self::right(p);
                    if Self::is_red(y) {
                        Self::set_red(y, false);
                        Self::set_red(p, true);
                        self.rotate_left(p);
                        p = Self::parent(x);
                        y = Self::right(p);
                    }
                    let l = Self::left(y);
                    let r = Self::right(y);
                    if !Self::is_red(l) && !Self::is_red(r) {
                        Self::set_red(y, true);
                        x = p;
                        p = Self::parent(x);
                    } else {
                        if !Self::is_red(r) {
                            Self::set_red(l, false);
                            Self::set_red(y, true);
                            self.rotate_right(y);
                            p = Self::parent(x);
                            y = Self::right(p);
                        }
                        if Self::is_red(p) {
                            Self::set_red(p, false);
                            Self::set_red(y, true);
                        }
                        Self::set_red(Self::right(y), false);
                        self.rotate_left(p);
                        x = self.root;
                        break;
                    }
                } else {
                    y = Self::left(p);
                    if Self::is_red(y) {
                        Self::set_red(y, false);
                        Self::set_red(p, true);
                        self.rotate_right(p);
                        p = Self::parent(x);
                        y = Self::left(p);
                    }
                    let l = Self::left(y);
                    let r = Self::right(y);
                    if !Self::is_red(l) && !Self::is_red(r) {
                        Self::set_red(y, true);
                        x = p;
                        p = Self::parent(x);
                    } else {
                        if !Self::is_red(l) {
                            Self::set_red(r, false);
                            Self::set_red(y, true);
                            self.rotate_left(y);
                            p = Self::parent(x);
                            y = Self::left(p);
                        }
                        if Self::is_red(p) {
                            Self::set_red(p, false);
                            Self::set_red(y, true);
                        }
                        Self::set_red(Self::left(y), false);
                        self.rotate_right(p);
                        x = self.root;
                        break;
                    }
                }
            }
            Self::set_red(x, false);
            p = Self::parent(null_x);
            if !p.is_null() {
                if Self::left(p) == null_x {
                    Self::set_left(p, ptr::null_mut());
                } else {
                    Self::set_right(p, ptr::null_mut());
                }
            } else if self.root == null_x {
                self.root = ptr::null_mut();
            }
        }
    }

    /// First node in `foreach_unordered__` order.
    // SAFETY: the caller holds the tree live and intact.
    pub(crate) unsafe fn first_postorder(mut node: *mut T) -> *mut T {
        if node.is_null() {
            return node;
        }
        loop {
            let child = Self::left(node);
            if !child.is_null() {
                node = child;
                continue;
            }
            let child = Self::right(node);
            if child.is_null() {
                return node;
            }
            node = child;
        }
    }

    /// Next node in `foreach_unordered__` order, even during destruction.
    // SAFETY: node, its parent and any unvisited sibling subtree are still live.
    pub(crate) unsafe fn postorder_successor(node: *mut T) -> *mut T {
        let p = Self::parent(node);
        if p.is_null() {
            return p;
        }
        let sibling = Self::right(p);
        if !sibling.is_null() && sibling != node {
            // SAFETY: the right subtree has not yet been visited.
            unsafe { Self::first_postorder(sibling) }
        } else {
            p
        }
    }

    /// Visit every node of an intact tree in `foreach_unordered__` order.
    // Port of erts/emulator/beam/erl_rbtree.h (foreach_unordered__: <prefix>_rbt_foreach),
    // OTP-29.1.1.
    /// Contract: the caller holds the tree live and intact, and the callback does not change it.
    pub(crate) fn foreach(&self, mut f: impl FnMut(*mut T)) {
        // SAFETY: the contract: every node reached from the root is live, and the node just
        // visited and its parent are still linked.
        unsafe {
            let mut node = Self::first_postorder(self.root);
            while !node.is_null() {
                f(node);
                node = Self::postorder_successor(node);
            }
        }
    }

    /// Destroy a detached tree in postorder, saving the next callback on reduction exhaustion.
    // Port of erts/emulator/beam/erl_rbtree.h (foreach_unordered__), OTP-29.1.1.
    // SAFETY: the owner has exclusive access and passes the same state on each resumption.
    pub(crate) unsafe fn foreach_destroy_yielding(
        &mut self,
        state: &mut YieldState<T>,
        mut reds: isize,
        mut cleanup: impl FnMut(*mut T) -> isize,
    ) -> isize {
        let mut node = if state.up {
            state.node
        } else {
            // SAFETY: the first invocation starts at a live root or null.
            unsafe { Self::first_postorder(self.root) }
        };
        if node.is_null() {
            return reds;
        }
        let mut resumed = state.up;
        loop {
            if !resumed && reds <= 0 {
                state.node = node;
                state.up = true;
                return 0;
            }
            resumed = false;
            let parent = Self::parent(node);
            reds -= cleanup(node);
            if parent.is_null() {
                self.root = ptr::null_mut();
                *state = YieldState::default();
                return reds.max(1);
            }
            let sibling = Self::right(parent);
            node = if !sibling.is_null() && sibling != node {
                // SAFETY: the unvisited right subtree is still live.
                unsafe { Self::first_postorder(sibling) }
            } else {
                parent
            };
        }
    }
}
