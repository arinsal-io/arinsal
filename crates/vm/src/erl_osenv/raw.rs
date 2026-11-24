//! Raw intrusive storage for the process environment.
//!
//! Port of `erts_osenv_t` and the `env_rbt_*` tree instance in
//! erts/emulator/sys/common/erl_osenv.c and erts/emulator/beam/erl_rbtree.h, OTP-29.1.1.

use std::cmp::Ordering;
use std::marker::PhantomData;
use std::mem::{MaybeUninit, align_of, size_of};
use std::ptr;
use std::slice;

type NodePtr = *mut EnvRbNode;

#[repr(C)]
struct EnvData {
    length: isize,
    data: *mut u8,
}

#[repr(C)]
struct EnvRbNode {
    parent: NodePtr,
    left: NodePtr,
    right: NodePtr,
    is_red: libc::c_int,
    key: EnvData,
    value: EnvData,
}

/// The Unix `erts_osenv_t`: root plus the two native storage counters.
pub(crate) struct ErlOsEnv {
    root: NodePtr,
    variable_count: usize,
    content_size: usize,
}

// SAFETY: nodes are exclusively mutated through `&mut self`; shared access only reads immutable
// nodes. The process-wide instance is protected by the environment rwlock in `erl_osenv.rs`.
unsafe impl Send for ErlOsEnv {}
// SAFETY: shared access follows the same immutability rule; the global rwlock excludes writers.
unsafe impl Sync for ErlOsEnv {}

impl ErlOsEnv {
    /// Initialize an empty `erts_osenv_t`.
    // Port of erts/emulator/sys/common/erl_osenv.c:166 (`erts_osenv_init`), OTP-29.1.1.
    pub(crate) const fn new() -> Self {
        Self {
            root: ptr::null_mut(),
            variable_count: 0,
            content_size: 0,
        }
    }

    /// `erts_osenv_put_native`: allocate one node block, then replace or insert it.
    // Port of erts/emulator/sys/common/erl_osenv.c:360-393 (`erts_osenv_put_native`), OTP-29.1.1.
    pub(crate) fn put(&mut self, key: &[u8], value: &[u8]) {
        let new_node = allocate_node(key, value);
        let old_node = lookup(self.root, key);
        if !old_node.is_null() {
            self.content_size -= node_key_len(old_node) + node_value_len(old_node);
            replace_node(&mut self.root, old_node, new_node);
            free_node(old_node);
        } else {
            insert_node(&mut self.root, new_node);
            self.variable_count += 1;
        }
        self.content_size += key.len() + value.len();
    }

    /// `erts_osenv_unset_native`.
    // Port of erts/emulator/sys/common/erl_osenv.c:396-409 (`erts_osenv_unset_native`), OTP-29.1.1.
    pub(crate) fn unset(&mut self, key: &[u8]) -> bool {
        let old_node = lookup(self.root, key);
        if old_node.is_null() {
            return false;
        }
        self.content_size -= node_key_len(old_node) + node_value_len(old_node);
        self.variable_count -= 1;
        delete_node(&mut self.root, old_node);
        free_node(old_node);
        true
    }

    /// `erts_osenv_get_native`; the returned bytes remain owned by this tree.
    // Port of erts/emulator/sys/common/erl_osenv.c:339-358 (`erts_osenv_get_native`), OTP-29.1.1.
    pub(crate) fn get(&self, key: &[u8]) -> Option<&[u8]> {
        let node = lookup(self.root, key);
        if node.is_null() {
            return None;
        }
        // SAFETY: `node` is a live allocation owned by `self`; its inline value range is initialized
        // and cannot be freed or replaced while this shared borrow of `self` is live.
        Some(unsafe { slice::from_raw_parts((*node).value.data, (*node).value.length as usize) })
    }

    /// `erts_osenv_merge` walks the source tree and inserts according to the overwrite flag.
    // Port of erts/emulator/sys/common/erl_osenv.c:188-207 (`merge_foreach`, `erts_osenv_merge`), OTP-29.1.1.
    pub(crate) fn merge(&mut self, with: &Self, overwrite: bool) {
        for (key, value) in with.iter() {
            if overwrite || lookup(self.root, key).is_null() {
                self.put(key, value);
            }
        }
    }

    /// `env_rbt_foreach` visits nodes in left/right/postorder tree-walk order.
    pub(crate) fn iter(&self) -> EnvIter<'_> {
        EnvIter {
            _env: PhantomData,
            next: first_postorder(self.root),
        }
    }

    pub(crate) fn len(&self) -> usize {
        self.variable_count
    }

    /// Storage reserved by `sys_drivers.c:add_spawn_env_block`.
    pub(crate) fn spawn_block_size(&self) -> usize {
        self.content_size + self.variable_count * 2
    }

    /// `erts_osenv_clear`: destroy the tree, then reset the environment counters.
    // Port of erts/emulator/sys/common/erl_osenv.c:178-181 (`erts_osenv_clear`), OTP-29.1.1.
    pub(crate) fn clear(&mut self) {
        let mut node = first_postorder(self.root);
        while !node.is_null() {
            let next = postorder_successor(node);
            free_node(node);
            node = next;
        }
        self.root = ptr::null_mut();
        self.variable_count = 0;
        self.content_size = 0;
    }
}

impl Drop for ErlOsEnv {
    fn drop(&mut self) {
        self.clear();
    }
}

/// A source-tree traversal whose item borrows the node's trailing bytes.
pub(crate) struct EnvIter<'a> {
    _env: PhantomData<&'a ErlOsEnv>,
    next: NodePtr,
}

impl<'a> Iterator for EnvIter<'a> {
    type Item = (&'a [u8], &'a [u8]);

    fn next(&mut self) -> Option<Self::Item> {
        let node = self.next;
        if node.is_null() {
            return None;
        }
        self.next = postorder_successor(node);
        // SAFETY: the iterator's shared borrow keeps the tree and all node allocations alive; only
        // an exclusive borrow can replace or delete a node.
        Some(unsafe {
            (
                slice::from_raw_parts((*node).key.data, (*node).key.length as usize),
                slice::from_raw_parts((*node).value.data, (*node).value.length as usize),
            )
        })
    }
}

/// The `env_rbtnode_t` and its key/value bytes are one `ERTS_ALC_T_ENVIRONMENT` block. OTP maps
/// that type to `ERTS_ALC_A_SYSTEM`, whose allocation functions are `erts_sys_alloc/free`.
// Port of erts/emulator/sys/common/erl_osenv.c:360-373 and erts/emulator/beam/erl_alloc.c:770,
// OTP-29.1.1.
fn allocate_node(key: &[u8], value: &[u8]) -> NodePtr {
    let bytes = size_of::<EnvRbNode>() + key.len() + value.len();
    // SAFETY: the system allocator returns suitably aligned storage for an object of any type.
    let node = unsafe { libc::malloc(bytes).cast::<EnvRbNode>() };
    if node.is_null() {
        std::alloc::handle_alloc_error(
            std::alloc::Layout::from_size_align(bytes, align_of::<EnvRbNode>())
                .expect("environment node layout"),
        );
    }
    let key_data = node.cast::<u8>().wrapping_add(size_of::<EnvRbNode>());
    let value_data = key_data.wrapping_add(key.len());
    // SAFETY: `malloc` returned `bytes` aligned bytes, the header and both inline payload ranges
    // are disjoint and in-bounds, and all fields are initialized before the node is published.
    unsafe {
        node.write(EnvRbNode {
            parent: ptr::null_mut(),
            left: ptr::null_mut(),
            right: ptr::null_mut(),
            is_red: 0,
            key: EnvData {
                length: key.len() as isize,
                data: key_data,
            },
            value: EnvData {
                length: value.len() as isize,
                data: value_data,
            },
        });
        ptr::copy_nonoverlapping(key.as_ptr(), key_data, key.len());
        ptr::copy_nonoverlapping(value.as_ptr(), value_data, value.len());
    }
    node
}

/// Release a node after `replace` or `delete` has detached it from the tree.
// Port of erts/emulator/sys/common/erl_osenv.c:172-175 (`destroy_foreach`) and :389-406,
// OTP-29.1.1.
fn free_node(node: NodePtr) {
    // SAFETY: every caller passes one live block returned by `allocate_node`, detached from all
    // tree links and not previously freed.
    unsafe { libc::free(node.cast()) }
}

fn node_key_len(node: NodePtr) -> usize {
    // SAFETY: callers pass a live node in this environment tree.
    unsafe { (*node).key.length as usize }
}

fn node_value_len(node: NodePtr) -> usize {
    // SAFETY: callers pass a live node in this environment tree.
    unsafe { (*node).value.length as usize }
}

fn compare_key(node: NodePtr, key: &[u8]) -> Ordering {
    // SAFETY: callers pass a live node; its key descriptor points to the initialized inline key.
    let stored_key =
        unsafe { slice::from_raw_parts((*node).key.data, (*node).key.length as usize) };
    key.cmp(stored_key)
}

/// `env_rbt_lookup` compares the byte prefix, then the native key lengths.
// Port of erts/emulator/beam/erl_rbtree.h:1252 (`env_rbt_lookup`) and
// erts/emulator/sys/common/erl_osenv.c:62-77 (`compare_env_keys`), OTP-29.1.1.
fn lookup(mut node: NodePtr, key: &[u8]) -> NodePtr {
    while !node.is_null() {
        match compare_key(node, key) {
            Ordering::Equal => return node,
            Ordering::Less => node = left(node),
            Ordering::Greater => node = right(node),
        }
    }
    ptr::null_mut()
}

fn parent(node: NodePtr) -> NodePtr {
    if node.is_null() {
        ptr::null_mut()
    } else {
        // SAFETY: non-null nodes are either live tree allocations or the initialized delete sentinel.
        unsafe { (*node).parent }
    }
}

fn left(node: NodePtr) -> NodePtr {
    if node.is_null() {
        ptr::null_mut()
    } else {
        // SAFETY: non-null nodes are either live tree allocations or the initialized delete sentinel.
        unsafe { (*node).left }
    }
}

fn right(node: NodePtr) -> NodePtr {
    if node.is_null() {
        ptr::null_mut()
    } else {
        // SAFETY: non-null nodes are either live tree allocations or the initialized delete sentinel.
        unsafe { (*node).right }
    }
}

fn is_red(node: NodePtr) -> bool {
    !node.is_null() && {
        // SAFETY: non-null nodes are either live tree allocations or the initialized delete sentinel.
        unsafe { (*node).is_red != 0 }
    }
}

fn set_parent(node: NodePtr, parent: NodePtr) {
    assert!(!node.is_null());
    // SAFETY: the caller maintains exclusive tree mutation and `node` is initialized for links.
    unsafe { (*node).parent = parent }
}

fn set_left(node: NodePtr, child: NodePtr) {
    assert!(!node.is_null());
    // SAFETY: the caller maintains exclusive tree mutation and `node` is initialized for links.
    unsafe { (*node).left = child }
}

fn set_right(node: NodePtr, child: NodePtr) {
    assert!(!node.is_null());
    // SAFETY: the caller maintains exclusive tree mutation and `node` is initialized for links.
    unsafe { (*node).right = child }
}

fn set_red(node: NodePtr, red: bool) {
    assert!(!node.is_null());
    // SAFETY: the caller maintains exclusive tree mutation and `node` is initialized for links.
    unsafe { (*node).is_red = i32::from(red) }
}

fn first_postorder(mut node: NodePtr) -> NodePtr {
    if node.is_null() {
        return node;
    }
    loop {
        if !left(node).is_null() {
            node = left(node);
        } else if !right(node).is_null() {
            node = right(node);
        } else {
            return node;
        }
    }
}

fn postorder_successor(node: NodePtr) -> NodePtr {
    let p = parent(node);
    if p.is_null() {
        ptr::null_mut()
    } else if node == left(p) && !right(p).is_null() {
        first_postorder(right(p))
    } else {
        p
    }
}

/// `left_rotate__`.
// Port of erts/emulator/beam/erl_rbtree.h:565 (`left_rotate__`), OTP-29.1.1.
fn rotate_left(root: &mut NodePtr, x: NodePtr) {
    let y = right(x);
    assert!(!y.is_null());
    let l = left(y);
    set_right(x, l);
    if !l.is_null() {
        set_parent(l, x);
    }
    let p = parent(x);
    set_parent(y, p);
    if p.is_null() {
        *root = y;
    } else if x == left(p) {
        set_left(p, y);
    } else {
        set_right(p, y);
    }
    set_left(y, x);
    set_parent(x, y);
}

/// `right_rotate__`.
// Port of erts/emulator/beam/erl_rbtree.h:602 (`right_rotate__`), OTP-29.1.1.
fn rotate_right(root: &mut NodePtr, x: NodePtr) {
    let y = left(x);
    assert!(!y.is_null());
    let r = right(y);
    set_left(x, r);
    if !r.is_null() {
        set_parent(r, x);
    }
    let p = parent(x);
    set_parent(y, p);
    if p.is_null() {
        *root = y;
    } else if x == right(p) {
        set_right(p, y);
    } else {
        set_left(p, y);
    }
    set_right(y, x);
    set_parent(x, y);
}

/// `replace__`: place `y` in the tree position occupied by `x`.
// Port of erts/emulator/beam/erl_rbtree.h:647 (`replace__`), OTP-29.1.1.
fn replace_node(root: &mut NodePtr, x: NodePtr, y: NodePtr) {
    let p = parent(x);
    if p.is_null() {
        *root = y;
    } else if x == left(p) {
        set_left(p, y);
    } else {
        set_right(p, y);
    }
    let l = left(x);
    if !l.is_null() {
        set_parent(l, y);
    }
    let r = right(x);
    if !r.is_null() {
        set_parent(r, y);
    }
    set_red(y, is_red(x));
    set_parent(y, p);
    set_right(y, r);
    set_left(y, l);
}

/// `insert_fixup__`.
// Port of erts/emulator/beam/erl_rbtree.h:939 (`insert_fixup__`), OTP-29.1.1.
fn insert_fixup(root: &mut NodePtr, mut x: NodePtr) {
    loop {
        let mut p = parent(x);
        let mut pp = parent(p);
        assert!(!p.is_null() && !pp.is_null());
        if p == left(pp) {
            let y = right(pp);
            if is_red(y) {
                set_red(y, false);
                set_red(p, false);
                set_red(pp, true);
                x = pp;
            } else {
                if x == right(p) {
                    x = p;
                    rotate_left(root, x);
                    p = parent(x);
                    pp = parent(p);
                }
                set_red(p, false);
                set_red(pp, true);
                rotate_right(root, pp);
                break;
            }
        } else {
            let y = left(pp);
            if is_red(y) {
                set_red(y, false);
                set_red(p, false);
                set_red(pp, true);
                x = pp;
            } else {
                if x == left(p) {
                    x = p;
                    rotate_right(root, x);
                    p = parent(x);
                    pp = parent(p);
                }
                set_red(p, false);
                set_red(pp, true);
                rotate_left(root, pp);
                break;
            }
        }
        if x == *root || !is_red(parent(x)) {
            break;
        }
    }
    set_red(*root, false);
}

/// `insert` after the caller has established that the key is absent.
// Port of erts/emulator/beam/erl_rbtree.h:1056-1129 (`insert_aux__`), OTP-29.1.1.
fn insert_node(root: &mut NodePtr, node: NodePtr) {
    // SAFETY: `node` is a newly allocated, exclusively owned environment node.
    unsafe {
        (*node).parent = ptr::null_mut();
        (*node).left = ptr::null_mut();
        (*node).right = ptr::null_mut();
        (*node).is_red = 0;
    }
    if root.is_null() {
        set_red(node, false);
        *root = node;
        return;
    }
    let mut x = *root;
    loop {
        let parent_node = x;
        match compare_nodes(node, x) {
            Ordering::Less => {
                x = left(x);
                if x.is_null() {
                    set_parent(node, parent_node);
                    set_left(parent_node, node);
                    break;
                }
            }
            Ordering::Greater | Ordering::Equal => {
                x = right(x);
                if x.is_null() {
                    set_parent(node, parent_node);
                    set_right(parent_node, node);
                    break;
                }
            }
        }
    }
    set_red(node, true);
    if is_red(parent(node)) {
        insert_fixup(root, node);
    }
}

fn compare_nodes(a: NodePtr, b: NodePtr) -> Ordering {
    // SAFETY: both arguments are live nodes whose inline key ranges are initialized.
    unsafe {
        slice::from_raw_parts((*a).key.data, (*a).key.length as usize).cmp(slice::from_raw_parts(
            (*b).key.data,
            (*b).key.length as usize,
        ))
    }
}

/// `delete` including its temporary stack node for black-leaf fixup.
// Port of erts/emulator/beam/erl_rbtree.h:705-929 (`delete`), OTP-29.1.1.
fn delete_node(root: &mut NodePtr, z: NodePtr) {
    let mut null_x_storage = MaybeUninit::<EnvRbNode>::uninit();
    let null_x = null_x_storage.as_mut_ptr();
    // SAFETY: `ERTS_RBT_INIT_EMPTY_TNODE` initializes only the temporary node's tree links and
    // color; deletion fixup never reads its key/value descriptors.
    unsafe {
        ptr::addr_of_mut!((*null_x).parent).write(ptr::null_mut());
        ptr::addr_of_mut!((*null_x).left).write(ptr::null_mut());
        ptr::addr_of_mut!((*null_x).right).write(ptr::null_mut());
        ptr::addr_of_mut!((*null_x).is_red).write(0);
    }

    let mut y = if left(z).is_null() || right(z).is_null() {
        z
    } else {
        let mut next = right(z);
        while !left(next).is_null() {
            next = left(next);
        }
        next
    };
    let mut x = left(y);
    if x.is_null() {
        x = right(y);
    }
    let spliced_is_black = !is_red(y);
    let mut p = parent(y);
    if !x.is_null() {
        set_parent(x, p);
    } else if spliced_is_black {
        x = null_x;
        set_red(x, false);
        set_parent(x, p);
        set_left(y, x);
    }

    if p.is_null() {
        *root = x;
    } else if y == left(p) {
        set_left(p, x);
    } else {
        set_right(p, x);
    }
    if y != z {
        replace_node(root, z, y);
    }

    if spliced_is_black {
        p = parent(x);
        while !is_red(x) && !p.is_null() {
            if x == left(p) {
                y = right(p);
                assert!(!y.is_null());
                if is_red(y) {
                    set_red(y, false);
                    set_red(p, true);
                    rotate_left(root, p);
                    p = parent(x);
                    y = right(p);
                }
                assert!(!y.is_null());
                let l = left(y);
                let r = right(y);
                if !is_red(l) && !is_red(r) {
                    set_red(y, true);
                    x = p;
                    p = parent(x);
                } else {
                    if r.is_null() || !is_red(r) {
                        set_red(l, false);
                        set_red(y, true);
                        rotate_right(root, y);
                        p = parent(x);
                        y = right(p);
                    }
                    if is_red(p) {
                        set_red(p, false);
                        set_red(y, true);
                    }
                    set_red(right(y), false);
                    rotate_left(root, p);
                    x = *root;
                    break;
                }
            } else {
                assert_eq!(x, right(p));
                y = left(p);
                assert!(!y.is_null());
                if is_red(y) {
                    set_red(y, false);
                    set_red(p, true);
                    rotate_right(root, p);
                    p = parent(x);
                    y = left(p);
                }
                assert!(!y.is_null());
                let l = left(y);
                let r = right(y);
                if !is_red(r) && !is_red(l) {
                    set_red(y, true);
                    x = p;
                    p = parent(x);
                } else {
                    if l.is_null() || !is_red(l) {
                        set_red(r, false);
                        set_red(y, true);
                        rotate_left(root, y);
                        p = parent(x);
                        y = left(p);
                    }
                    if is_red(p) {
                        set_red(p, false);
                        set_red(y, true);
                    }
                    set_red(left(y), false);
                    rotate_right(root, p);
                    x = *root;
                    break;
                }
            }
        }
        set_red(x, false);
        x = null_x;
        p = parent(x);
        if !p.is_null() {
            if left(p) == x {
                set_left(p, ptr::null_mut());
            } else {
                set_right(p, ptr::null_mut());
            }
        } else if *root == x {
            *root = ptr::null_mut();
        }
    }
}

/// `env_rbt_lookup` plus `env_rbt_foreach` order, for differential structure coverage.
#[cfg(test)]
mod tests {
    use super::ErlOsEnv;
    use std::collections::BTreeMap;

    #[test]
    fn osenv_intrusive_tree_insert_replace_unset_and_merge() {
        let mut env = ErlOsEnv::new();
        let mut expected = BTreeMap::new();
        for index in (0..512).rev() {
            let key = format!("key-{index:04}").into_bytes();
            let value = format!("value-{index}").into_bytes();
            env.put(&key, &value);
            expected.insert(key, value);
        }
        for index in (0..512).step_by(2) {
            let key = format!("key-{index:04}").into_bytes();
            let value = format!("replacement-{index}").into_bytes();
            env.put(&key, &value);
            expected.insert(key, value);
        }
        for index in (0..512).step_by(3) {
            let key = format!("key-{index:04}").into_bytes();
            assert_eq!(env.unset(&key), expected.remove(&key).is_some());
        }
        similar_asserts::assert_eq!(
            env.iter()
                .map(|(key, value)| (key.to_vec(), value.to_vec()))
                .collect::<BTreeMap<_, _>>(),
            expected
        );
        assert_eq!(env.len(), expected.len());

        let mut with = ErlOsEnv::new();
        with.put(b"key-0001", b"merged");
        with.put(b"new-key", b"new-value");
        env.merge(&with, false);
        assert_eq!(env.get(b"key-0001"), Some(&b"value-1"[..]));
        assert_eq!(env.get(b"new-key"), Some(&b"new-value"[..]));
        env.merge(&with, true);
        assert_eq!(env.get(b"key-0001"), Some(&b"merged"[..]));
        assert_eq!(
            env.spawn_block_size(),
            env.iter().map(|(k, v)| k.len() + v.len() + 2).sum()
        );
        env.clear();
        assert_eq!(env.len(), 0);
        assert_eq!(env.spawn_block_size(), 0);
        assert!(env.iter().next().is_none());
    }
}
