//! Raw intrusive storage for the process environment.
//!
//! Port of `erts_osenv_t` and the `env_rbt_*` tree instance in
//! erts/emulator/sys/common/erl_osenv.c and erts/emulator/beam/erl_rbtree.h, OTP-29.1.1.

use arinsal_thr_progress::erts_cache_aligned;
use std::cell::UnsafeCell;
use std::cmp::Ordering;
use std::marker::PhantomData;
use std::mem::{align_of, size_of};
use std::ops::{Deref, DerefMut};
use std::pin::Pin;
use std::ptr;
use std::slice;

use arinsal_alloc::ethread::{
    ErtsRwMtx, ErtsRwMtxStatic, EthrRwMutexOptions, EthrRwMutexReadGuard, EthrRwMutexWriteGuard,
};

use crate::erl_rbtree::raw::{Links, Rbt};

// Port of erts/emulator/sys/unix/sys_env.c (sysenv_global_env, sysenv_rwmtx), OTP-29.1.1.
struct SysenvGlobalEnv(UnsafeCell<ErlOsEnv>);

// SAFETY: every access to the global environment holds SYSENV_RWMTX.
unsafe impl Sync for SysenvGlobalEnv {}

erts_cache_aligned! {
    static SYSENV_GLOBAL_ENV: SysenvGlobalEnv = SysenvGlobalEnv(UnsafeCell::new(ErlOsEnv::new()));
}
erts_cache_aligned! {
    static SYSENV_RWMTX: ErtsRwMtxStatic = ErtsRwMtxStatic::new();
}

/// Initializes `sysenv_rwmtx`.
// Port of erts/emulator/sys/unix/sys_env.c (erts_sys_env_init), OTP-29.1.1.
pub(super) fn init_sysenv_rwmtx() {
    SYSENV_RWMTX.init(EthrRwMutexOptions::default());
}

fn sysenv_rwmtx() -> Pin<&'static ErtsRwMtx> {
    SYSENV_RWMTX.get()
}

/// The global environment under the read lock of `sysenv_rwmtx`.
pub(crate) struct GlobalOsEnvRead {
    _held: EthrRwMutexReadGuard<'static>,
}

/// The global environment under the write lock of `sysenv_rwmtx`.
pub(crate) struct GlobalOsEnvWrite {
    _held: EthrRwMutexWriteGuard<'static>,
}

// Port of erts/emulator/sys/unix/sys_env.c (erts_sys_rlock_global_osenv), OTP-29.1.1.
pub(super) fn erts_sys_rlock_global_osenv() -> GlobalOsEnvRead {
    GlobalOsEnvRead {
        _held: sysenv_rwmtx().read(),
    }
}

// Port of erts/emulator/sys/unix/sys_env.c (erts_sys_rwlock_global_osenv), OTP-29.1.1.
pub(super) fn erts_sys_rwlock_global_osenv() -> GlobalOsEnvWrite {
    GlobalOsEnvWrite {
        _held: sysenv_rwmtx().write(),
    }
}

impl Deref for GlobalOsEnvRead {
    type Target = ErlOsEnv;

    fn deref(&self) -> &ErlOsEnv {
        // SAFETY: the read lock excludes writers for the guard's lifetime.
        unsafe { &*SYSENV_GLOBAL_ENV.0.get() }
    }
}

impl Deref for GlobalOsEnvWrite {
    type Target = ErlOsEnv;

    fn deref(&self) -> &ErlOsEnv {
        // SAFETY: the write lock excludes every other reader and writer.
        unsafe { &*SYSENV_GLOBAL_ENV.0.get() }
    }
}

impl DerefMut for GlobalOsEnvWrite {
    fn deref_mut(&mut self) -> &mut ErlOsEnv {
        // SAFETY: the write lock and the exclusive guard borrow make this the only reference.
        unsafe { &mut *SYSENV_GLOBAL_ENV.0.get() }
    }
}

type NodePtr = *mut EnvRbNode;
type EnvRbt = Rbt<EnvRbNode, libc::c_int, 0>;

#[repr(C)]
struct EnvData {
    length: isize,
    data: *mut u8,
}

#[repr(C)]
struct EnvRbNode {
    links: Links<Self, libc::c_int>,
    key: EnvData,
    value: EnvData,
}

/// The Unix `erts_osenv_t`: root plus the two native storage counters.
pub(crate) struct ErlOsEnv {
    tree: EnvRbt,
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
            tree: EnvRbt::new(),
            variable_count: 0,
            content_size: 0,
        }
    }

    /// `erts_osenv_put_native`: allocate one node block, then replace or insert it.
    // Port of erts/emulator/sys/common/erl_osenv.c:360-393 (`erts_osenv_put_native`), OTP-29.1.1.
    pub(crate) fn put(&mut self, key: &[u8], value: &[u8]) {
        let new_node = allocate_node(key, value);
        let old_node = self.lookup(key);
        if !old_node.is_null() {
            self.content_size -= node_key_len(old_node) + node_value_len(old_node);
            // SAFETY: the old node is linked and the new one is detached.
            unsafe { self.tree.replace(old_node, new_node) };
            free_node(old_node);
        } else {
            // SAFETY: the fresh allocation and the live tree are exclusively owned here.
            unsafe {
                self.tree
                    .insert(new_node, false, |node| compare_key(node, key))
            };
            self.variable_count += 1;
        }
        self.content_size += key.len() + value.len();
    }

    /// `erts_osenv_unset_native`.
    // Port of erts/emulator/sys/common/erl_osenv.c:396-409 (`erts_osenv_unset_native`), OTP-29.1.1.
    pub(crate) fn unset(&mut self, key: &[u8]) -> bool {
        let old_node = self.lookup(key);
        if old_node.is_null() {
            return false;
        }
        self.content_size -= node_key_len(old_node) + node_value_len(old_node);
        self.variable_count -= 1;
        // SAFETY: the exclusive environment borrow owns the tree containing this node.
        unsafe { self.tree.delete(old_node) };
        free_node(old_node);
        true
    }

    /// `erts_osenv_get_native`; the returned bytes remain owned by this tree.
    // Port of erts/emulator/sys/common/erl_osenv.c:339-358 (`erts_osenv_get_native`), OTP-29.1.1.
    pub(crate) fn get(&self, key: &[u8]) -> Option<&[u8]> {
        let node = self.lookup(key);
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
            if overwrite || self.lookup(key).is_null() {
                self.put(key, value);
            }
        }
    }

    /// `env_rbt_foreach` visits nodes in left/right/postorder tree-walk order.
    pub(crate) fn iter(&self) -> EnvIter<'_> {
        EnvIter {
            _env: PhantomData,
            // SAFETY: this iterator borrows the live tree until it finishes.
            next: unsafe { EnvRbt::first_postorder(self.tree.root) },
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
        // SAFETY: the first node, then each successor, remains live until visited.
        let mut node = unsafe { EnvRbt::first_postorder(self.tree.root) };
        while !node.is_null() {
            // SAFETY: the current node and every unvisited ancestor and sibling are live.
            let next = unsafe { EnvRbt::postorder_successor(node) };
            free_node(node);
            node = next;
        }
        self.tree.root = ptr::null_mut();
        self.variable_count = 0;
        self.content_size = 0;
    }

    // Port of erts/emulator/beam/erl_rbtree.h (env_rbt_lookup), OTP-29.1.1.
    fn lookup(&self, key: &[u8]) -> NodePtr {
        // SAFETY: the environment's shared borrow keeps all linked nodes live and immutable.
        unsafe { self.tree.lookup(|node| compare_key(node, key)) }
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
        // SAFETY: this iterator borrows the live tree until it finishes.
        self.next = unsafe { EnvRbt::postorder_successor(node) };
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
            links: Links::empty(),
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
