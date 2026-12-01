//! Port of erts/emulator/sys/common/erl_mmap.c, OTP-29.1.1.

use crate::raw::ERTS_MMAP_SUPERALIGNED_SIZE;
use std::cmp::Ordering;
use std::mem::{offset_of, size_of};

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct RbtNode {
    parent_and_color: usize,
    left: Node,
    right: Node,
}

#[repr(transparent)]
#[derive(Clone, Copy, Default, Eq, PartialEq)]
struct Node(usize);

impl Node {
    const NULL: Self = Self(0);

    fn get(self) -> RbtNode {
        // SAFETY: Non-null links point to live descriptor nodes or the deletion sentinel;
        // all trees and descriptors are accessed under the mapper mutex.
        unsafe { (self.0 as *const RbtNode).read() }
    }

    fn set(self, value: RbtNode) {
        // SAFETY: The mapper mutex gives exclusive access to this live node.
        unsafe { (self.0 as *mut RbtNode).write(value) }
    }

    fn update(self, edit: impl FnOnce(&mut RbtNode)) {
        let mut data = self.get();
        edit(&mut data);
        self.set(data);
    }

    fn child(self, right: bool) -> Self {
        let node = self.get();
        if right { node.right } else { node.left }
    }

    fn set_child(self, right: bool, child: Self) {
        self.update(|node| {
            if right {
                node.right = child;
            } else {
                node.left = child;
            }
        });
    }

    fn parent(self) -> Self {
        Self(self.get().parent_and_color & !1)
    }

    fn set_parent(self, parent: Self) {
        self.update(|node| node.parent_and_color = parent.0 | (node.parent_and_color & 1));
    }

    fn red(self) -> bool {
        self != Self::NULL && self.get().parent_and_color & 1 != 0
    }

    fn set_red(self, red: bool) {
        self.update(|node| node.parent_and_color = (node.parent_and_color & !1) | usize::from(red));
    }
}

#[repr(C)]
struct FreeSegDesc {
    size_node: RbtNode,
    address_node: RbtNode,
    start: usize,
    end: usize,
}

#[derive(Clone, Copy, Eq, PartialEq)]
pub(crate) struct Descriptor(usize);

impl Descriptor {
    pub(crate) const SIZE: usize = size_of::<FreeSegDesc>();

    pub(crate) fn at(address: usize) -> Self {
        Self(address)
    }

    pub(crate) fn start(self) -> usize {
        // SAFETY: A live descriptor occupies one slot on a committed descriptor page.
        unsafe { std::ptr::addr_of!((*(self.0 as *const FreeSegDesc)).start).read() }
    }

    pub(crate) fn end(self) -> usize {
        // SAFETY: A live descriptor occupies one slot on a committed descriptor page.
        unsafe { std::ptr::addr_of!((*(self.0 as *const FreeSegDesc)).end).read() }
    }

    pub(crate) fn set_start(self, start: usize) {
        // SAFETY: The mapper mutex gives exclusive access to the committed slot.
        unsafe { std::ptr::addr_of_mut!((*(self.0 as *mut FreeSegDesc)).start).write(start) }
    }

    fn set_bounds(self, start: usize, end: usize) {
        self.set_start(start);
        // SAFETY: The mapper mutex gives exclusive access to the committed slot.
        unsafe { std::ptr::addr_of_mut!((*(self.0 as *mut FreeSegDesc)).end).write(end) }
    }

    pub(crate) fn address(self) -> usize {
        self.0
    }

    fn node(self, order: Order) -> Node {
        Node(self.0 + order.offset())
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Order {
    Address,
    SuperalignedSizeAddress,
    SizeReverseAddress,
}

impl Order {
    fn offset(self) -> usize {
        if self == Self::Address {
            offset_of!(FreeSegDesc, address_node)
        } else {
            offset_of!(FreeSegDesc, size_node)
        }
    }

    fn descriptor(self, node: Node) -> Descriptor {
        Descriptor(node.0 - self.offset())
    }

    // Port of usable_size, erl_mmap.c.
    fn usable_size(self, segment: Descriptor) -> isize {
        let start = segment.start();
        let end = segment.end();
        if self == Self::SuperalignedSizeAddress {
            let align = ERTS_MMAP_SUPERALIGNED_SIZE;
            (end & !(align - 1)) as isize - start.next_multiple_of(align) as isize
        } else {
            (end - start) as isize
        }
    }

    // Port of cmp_with_node, erl_mmap.c.
    fn compare(self, lhs: Descriptor, rhs: Descriptor) -> Ordering {
        let address = || lhs.start().cmp(&rhs.start());
        if self == Self::Address {
            return address();
        }
        ((lhs.end() - lhs.start()) as isize)
            .cmp(&self.usable_size(rhs))
            .then_with(|| {
                if self == Self::SizeReverseAddress {
                    address().reverse()
                } else {
                    address()
                }
            })
    }
}

struct RbTree {
    root: Node,
    order: Order,
}

impl RbTree {
    const fn new(order: Order) -> Self {
        Self {
            root: Node::NULL,
            order,
        }
    }

    fn relink(&mut self, parent: Node, old: Node, new: Node) {
        if parent == Node::NULL {
            self.root = new;
        } else {
            parent.set_child(old == parent.child(true), new);
        }
    }

    // Port of left_rotate and right_rotate, erl_mmap.c.
    fn rotate(&mut self, node: Node, right: bool) {
        let child = node.child(!right);
        let middle = child.child(right);
        node.set_child(!right, middle);
        if middle != Node::NULL {
            middle.set_parent(node);
        }
        let parent = node.parent();
        child.set_parent(parent);
        self.relink(parent, node, child);
        child.set_child(right, node);
        node.set_parent(child);
    }

    // Port of rbt_insert, erl_mmap.c.
    fn insert(&mut self, desc: Descriptor) {
        let node = desc.node(self.order);
        let mut parent = self.root;
        if parent == Node::NULL {
            node.set(RbtNode::default());
            self.root = node;
            return;
        }
        loop {
            let order = self.order.compare(desc, self.order.descriptor(parent));
            let right = order != Ordering::Less;
            let child = parent.child(right);
            if child == Node::NULL {
                node.set(RbtNode {
                    parent_and_color: parent.0 | 1,
                    ..RbtNode::default()
                });
                parent.set_child(right, node);
                break;
            }
            parent = child;
        }
        if parent.red() {
            self.insert_fixup(node);
        }
    }

    // Port of tree_insert_fixup, erl_mmap.c.
    fn insert_fixup(&mut self, mut node: Node) {
        while node != self.root && node.parent().red() {
            let mut parent = node.parent();
            let grandparent = parent.parent();
            let right = parent == grandparent.child(true);
            let uncle = grandparent.child(!right);
            if uncle.red() {
                uncle.set_red(false);
                parent.set_red(false);
                grandparent.set_red(true);
                node = grandparent;
            } else {
                if node == parent.child(!right) {
                    self.rotate(parent, right);
                    parent = node;
                }
                parent.set_red(false);
                grandparent.set_red(true);
                self.rotate(grandparent, !right);
                break;
            }
        }
        self.root.set_red(false);
    }

    // Port of replace, erl_mmap.c.
    fn replace(&mut self, node: Node, successor: Node) {
        let value = node.get();
        self.relink(node.parent(), node, successor);
        for child in [value.left, value.right] {
            if child != Node::NULL {
                child.set_parent(successor);
            }
        }
        successor.set(value);
    }

    // Port of rbt_delete, erl_mmap.c.
    fn delete(&mut self, desc: Descriptor) {
        let node = desc.node(self.order);
        let value = node.get();
        let mut splice = node;
        if value.left != Node::NULL && value.right != Node::NULL {
            splice = value.right;
            while splice.child(false) != Node::NULL {
                splice = splice.child(false);
            }
        }
        let black = !splice.red();
        let parent = splice.parent();
        let value = splice.get();
        let mut child = if value.left == Node::NULL {
            value.right
        } else {
            value.left
        };
        let use_sentinel = child == Node::NULL && black;
        let mut null_node = RbtNode::default();
        let sentinel = Node(std::ptr::from_mut(&mut null_node).expose_provenance());
        if child != Node::NULL {
            child.set_parent(parent);
        } else if use_sentinel {
            child = sentinel;
            child.set_parent(parent);
            splice.set_child(false, child);
        }
        self.relink(parent, splice, child);
        if splice != node {
            self.replace(node, splice);
        }
        if black {
            self.delete_fixup(child);
        }
        if use_sentinel {
            self.relink(sentinel.parent(), sentinel, Node::NULL);
        }
    }

    // Port of the fixup loop in rbt_delete, erl_mmap.c.
    fn delete_fixup(&mut self, mut node: Node) {
        while !node.red() && node.parent() != Node::NULL {
            let parent = node.parent();
            let right = node == parent.child(true);
            let mut sibling = parent.child(!right);
            if sibling.red() {
                sibling.set_red(false);
                parent.set_red(true);
                self.rotate(parent, right);
                sibling = parent.child(!right);
            }
            if !sibling.child(right).red() && !sibling.child(!right).red() {
                sibling.set_red(true);
            } else {
                if !sibling.child(!right).red() {
                    sibling.child(right).set_red(false);
                    sibling.set_red(true);
                    self.rotate(sibling, !right);
                    sibling = parent.child(!right);
                }
                if parent.red() {
                    parent.set_red(false);
                    sibling.set_red(true);
                }
                sibling.child(!right).set_red(false);
                self.rotate(parent, right);
                node = self.root;
                break;
            }
            node = parent;
        }
        node.set_red(false);
    }
}

/// Port of ErtsFreeSegMap and init_free_seg_map, erl_mmap.c.
pub(crate) struct FreeSegMap {
    stree: RbTree,
    atree: RbTree,
    pub(crate) nseg: usize,
}

impl FreeSegMap {
    pub(crate) const fn new(order: Order) -> Self {
        Self {
            stree: RbTree::new(order),
            atree: RbTree::new(Order::Address),
            nseg: 0,
        }
    }

    // Port of adjacent_free_seg, erl_mmap.c.
    pub(crate) fn adjacent(
        &self,
        start: usize,
        end: usize,
    ) -> (Option<Descriptor>, Option<Descriptor>) {
        let mut under = None;
        let mut over = None;
        let mut node = self.atree.root;
        while node != Node::NULL {
            let desc = Order::Address.descriptor(node);
            if start < desc.start() {
                if end == desc.start() {
                    over = Some(desc);
                }
                node = node.child(false);
            } else {
                if start == desc.end() {
                    under = Some(desc);
                }
                node = node.child(true);
            }
        }
        (under, over)
    }

    // Port of lookup_free_seg, erl_mmap.c.
    pub(crate) fn lookup(&self, size: usize) -> Option<Descriptor> {
        let mut best = None;
        let mut node = self.stree.root;
        let order = self.stree.order;
        while node != Node::NULL {
            let desc = order.descriptor(node);
            if order.usable_size(desc) < size as isize {
                node = node.child(true);
            } else {
                best = Some(desc);
                node = node.child(false);
            }
        }
        best
    }

    // Port of insert_free_seg, erl_mmap.c.
    pub(crate) fn insert(&mut self, desc: Descriptor, start: usize, end: usize) {
        desc.set_bounds(start, end);
        self.atree.insert(desc);
        self.stree.insert(desc);
        self.nseg += 1;
    }

    // Port of resize_free_seg, erl_mmap.c.
    pub(crate) fn resize(&mut self, desc: Descriptor, start: usize, end: usize) {
        self.stree.delete(desc);
        desc.set_bounds(start, end);
        self.stree.insert(desc);
    }

    // Port of delete_free_seg, erl_mmap.c.
    pub(crate) fn delete(&mut self, desc: Descriptor) {
        self.atree.delete(desc);
        self.stree.delete(desc);
        self.nseg -= 1;
    }
}
