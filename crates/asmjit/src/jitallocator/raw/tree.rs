//! Port of erts/emulator/asmjit/support/arenatree.h, OTP-29.1.1.

use super::Block;
use core::ptr;

const RED: usize = 1;
type Link = *mut TreeNode;

// ArenaTreeNode stores its color in the low bit of its left link.
#[repr(C)]
pub(super) struct TreeNode([Link; 2]);

impl TreeNode {
    pub(super) const fn new() -> Self {
        Self([ptr::null_mut(); 2])
    }

    fn child(node: Link, right: bool) -> Link {
        // SAFETY: tree walkers pass a linked node or their live false root.
        unsafe { (*node).0[usize::from(right)].map_addr(|addr| addr & !RED) }
    }

    fn set_child(node: Link, right: bool, child: Link) {
        // SAFETY: tree walkers hold exclusive access to this linked node or false root.
        unsafe {
            let link = &mut (*node).0[usize::from(right)];
            *link = child.map_addr(|addr| addr | (link.addr() & RED));
        }
    }

    fn is_red(node: Link) -> bool {
        // SAFETY: non-null nodes are linked and the allocator lock excludes mutation.
        !node.is_null() && unsafe { (*node).0[0].addr() & RED != 0 }
    }

    fn color(node: Link, red: bool) {
        // SAFETY: rotations and color flips pass a non-null node under the allocator lock.
        unsafe { (*node).0[0] = (*node).0[0].map_addr(|addr| (addr & !RED) | usize::from(red)) };
    }

    fn rx(node: Link) -> usize {
        // SAFETY: comparisons only involve linked nodes or the inserted block. TreeNode is
        // the first field of Block.
        unsafe { (*node.cast::<Block>()).mapping.rx.addr() }
    }
}

use TreeNode as Node;

pub(super) struct ArenaTree {
    root: Link,
}

impl ArenaTree {
    pub(super) const fn new() -> Self {
        Self {
            root: ptr::null_mut(),
        }
    }

    // Port of erts/emulator/asmjit/support/arenatree.h (ArenaTree::get), OTP-29.1.1.
    // The RX range comparison is JitAllocatorBlock::operator< and operator>.
    pub(super) fn get(&self, rx: *const u8) -> *mut Block {
        let address = rx.addr();
        let mut node = self.root;
        while !node.is_null() {
            let block = node.cast::<Block>();
            // SAFETY: the tree contains the first fields of its live blocks under the lock.
            let (start, end) = unsafe {
                let start = (*block).mapping.rx.addr();
                (start, start + (*block).block_size)
            };
            if address >= start && address < end {
                return block;
            }
            node = Node::child(node, address >= end);
        }
        ptr::null_mut()
    }

    // Port of erts/emulator/asmjit/support/arenatree.h (ArenaTree::insert), OTP-29.1.1.
    pub(super) fn insert(&mut self, block: *mut Block) {
        let node = block.cast::<TreeNode>();
        if self.root.is_null() {
            self.root = node;
            return;
        }
        let mut head = TreeNode([ptr::null_mut(), self.root]);
        let mut iterator = &raw mut head;
        let mut grandparent = ptr::null_mut();
        let mut parent = ptr::null_mut();
        let mut current = self.root;
        let mut direction = false;
        let mut last = false;
        Node::color(node, true);

        loop {
            if current.is_null() {
                current = node;
                Node::set_child(parent, direction, node);
            } else if Node::is_red(Node::child(current, false))
                && Node::is_red(Node::child(current, true))
            {
                Node::color(current, true);
                Node::color(Node::child(current, false), false);
                Node::color(Node::child(current, true), false);
            }

            if Node::is_red(current) && Node::is_red(parent) {
                let right = Node::child(iterator, true) == grandparent;
                let rotated = if current == Node::child(parent, last) {
                    Self::single_rotate(grandparent, !last)
                } else {
                    Self::double_rotate(grandparent, !last)
                };
                Node::set_child(iterator, right, rotated);
            }

            if current == node {
                break;
            }
            last = direction;
            direction = Node::rx(current) < Node::rx(node);
            if !grandparent.is_null() {
                iterator = grandparent;
            }
            grandparent = parent;
            parent = current;
            current = Node::child(current, direction);
        }

        self.root = Node::child(&raw mut head, true);
        Node::color(self.root, false);
    }

    // Port of erts/emulator/asmjit/support/arenatree.h (ArenaTree::remove), OTP-29.1.1.
    pub(super) fn remove(&mut self, block: *mut Block) {
        let node = block.cast::<TreeNode>();
        let mut head = TreeNode([ptr::null_mut(), self.root]);
        let head = &raw mut head;
        let mut parent = ptr::null_mut();
        let mut current = head;
        let mut found = ptr::null_mut();
        let mut found_grandparent = ptr::null_mut();
        let mut direction = true;

        while !Node::child(current, direction).is_null() {
            let last = direction;
            let grandparent = parent;
            parent = current;
            current = Node::child(current, direction);
            direction = Node::rx(current) < Node::rx(node);
            if current == node {
                found = current;
                found_grandparent = grandparent;
            }

            if !Node::is_red(current) && !Node::is_red(Node::child(current, direction)) {
                if Node::is_red(Node::child(current, !direction)) {
                    let child = Self::single_rotate(current, direction);
                    Node::set_child(parent, last, child);
                    parent = child;
                } else {
                    let sibling = Node::child(parent, !last);
                    if !sibling.is_null() {
                        if !Node::is_red(Node::child(sibling, !last))
                            && !Node::is_red(Node::child(sibling, last))
                        {
                            Node::color(parent, false);
                            Node::color(sibling, true);
                            Node::color(current, true);
                        } else {
                            let right = Node::child(grandparent, true) == parent;
                            let child = if Node::is_red(Node::child(sibling, last)) {
                                Self::double_rotate(parent, last)
                            } else {
                                Self::single_rotate(parent, last)
                            };
                            Node::set_child(grandparent, right, child);
                            Node::color(current, true);
                            Node::color(child, true);
                            Node::color(Node::child(child, false), false);
                            Node::color(Node::child(child, true), false);
                        }
                    }
                }
            }
        }

        debug_assert_eq!(found, node);
        Node::set_child(
            parent,
            Node::child(parent, true) == current,
            Node::child(current, Node::child(current, false).is_null()),
        );
        if found != current {
            let mut replace_from = if found_grandparent.is_null() {
                head
            } else {
                found_grandparent
            };
            direction = replace_from == head || Node::rx(replace_from) < Node::rx(node);
            loop {
                let child = Node::child(replace_from, direction);
                if child == found {
                    Node::set_child(replace_from, direction, current);
                    // SAFETY: both nodes are live and distinct. Copy only their tree links and color.
                    unsafe { (*current).0 = (*found).0 };
                    break;
                }
                replace_from = child;
                direction = Node::rx(replace_from) < Node::rx(node);
            }
        }
        self.root = Node::child(head, true);
        if !self.root.is_null() {
            Node::color(self.root, false);
        }
    }

    // Port of erts/emulator/asmjit/support/arenatree.h (ArenaTree::_single_rotate).
    fn single_rotate(root: Link, direction: bool) -> Link {
        let save = Node::child(root, !direction);
        Node::set_child(root, !direction, Node::child(save, direction));
        Node::set_child(save, direction, root);
        Node::color(root, true);
        Node::color(save, false);
        save
    }

    // Port of erts/emulator/asmjit/support/arenatree.h (ArenaTree::_double_rotate).
    fn double_rotate(root: Link, direction: bool) -> Link {
        let child = Node::child(root, !direction);
        Node::set_child(root, !direction, Self::single_rotate(child, !direction));
        Self::single_rotate(root, direction)
    }
}
