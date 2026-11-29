//! Monitor and link nodes and the per-process containers that hold them: red-black trees keyed
//! by reference or pid, and doubly linked circular lists. A monitor keeps both of its halves in
//! one allocation, so the origin and the target process each own one node of it; a local link is
//! one node per process.
//!
//! Port of erts/emulator/beam/erl_monitor_link.h/.c (`ErtsMonLnkNode`, `ErtsMonitorData`,
//! `ErtsILink`, the `erts_monitor_tree_*`, `erts_monitor_list_*`, `erts_link_tree_*` operations,
//! `erts_monitor_release`) and the tree operations erl_rbtree.h instantiates for them as
//! `mon_lnk_rbt_*` (insert, delete, lookup, unordered foreach and foreach_destroy), OTP-29.1.1.
//!
//! All raw-pointer work on nodes is confined to this module. Nodes are reached only through:
//! - owned handles ([`Monitor`], [`Link`]), each owning one node (erts: the half a process holds
//!   and releases with `erts_monitor_release` / `erts_link_release`);
//! - containers ([`MonLnkTree`], [`MonitorList`]) that take handles in and give them back out;
//! - borrowed views ([`MonitorRef`], [`MonitorMut`], [`LinkRef`], [`LinkMut`]) whose lifetime is
//!   tied to the container or handle they came from.
//!
//! The keys are the VM's 64-bit reference ids and pid data. References compare as erts
//! `ml_cmp_keys` compares internal references (memcmp of the reference number words), pids by
//! value.

use arinsal_term::Term;
use arinsal_term::message::sigtag;
use std::cell::UnsafeCell;
use std::cmp::Ordering;
use std::marker::PhantomData;
use std::mem::offset_of;
use std::ptr::NonNull;
use std::sync::atomic::{AtomicU32, Ordering as AtomicOrdering};

mod raw;

type NodePtr = NonNull<MonLnkNode>;

/// Monitor and link node types (`ERTS_MON_TYPE_*`, `ERTS_LNK_TYPE_*`).
#[allow(dead_code)]
pub(crate) mod node_type {
    pub(crate) const MONITOR_PROC: u32 = 0;
    pub(crate) const MONITOR_PORT: u32 = 1;
    pub(crate) const MONITOR_TIME_OFFSET: u32 = 2;
    pub(crate) const MONITOR_DIST_PROC: u32 = 3;
    pub(crate) const MONITOR_DIST_PORT: u32 = 4;
    pub(crate) const MONITOR_RESOURCE: u32 = 5;
    pub(crate) const MONITOR_NODE: u32 = 6;
    pub(crate) const MONITOR_NODES: u32 = 7;
    pub(crate) const MONITOR_SUSPEND: u32 = 8;
    pub(crate) const MONITOR_ALIAS: u32 = 9;
    pub(crate) const LINK_PROC: u32 = MONITOR_ALIAS + 1;
    pub(crate) const LINK_PORT: u32 = MONITOR_ALIAS + 2;
    pub(crate) const LINK_DIST_PROC: u32 = MONITOR_ALIAS + 3;
    pub(crate) const LINK_DIST_PORT: u32 = MONITOR_ALIAS + 4;
}

/// Node flags (`ERTS_ML_*` in erl_monitor_link.h).
#[allow(dead_code)]
pub(crate) mod node_flag {
    const TYPE_BITS: u32 = 5;
    pub(crate) const TYPE_MASK: u32 = (1 << TYPE_BITS) - 1;
    const STATE_ALIAS_BITS: u32 = 2;
    const STATE_ALIAS_SHIFT: u32 = TYPE_BITS;
    pub(crate) const STATE_ALIAS_MASK: u32 = ((1 << STATE_ALIAS_BITS) - 1) << STATE_ALIAS_SHIFT;
    pub(crate) const STATE_ALIAS_NONE: u32 = 0;
    pub(crate) const STATE_ALIAS_UNALIAS: u32 = 1 << STATE_ALIAS_SHIFT;
    pub(crate) const STATE_ALIAS_DEMONITOR: u32 = 2 << STATE_ALIAS_SHIFT;
    pub(crate) const STATE_ALIAS_ONCE: u32 = 3 << STATE_ALIAS_SHIFT;
    const BASE: u32 = TYPE_BITS + STATE_ALIAS_BITS;
    pub(crate) const TARGET: u32 = 1 << BASE;
    pub(crate) const IN_TABLE: u32 = 1 << (BASE + 1);
    pub(crate) const IN_SUBTABLE: u32 = 1 << (BASE + 2);
    pub(crate) const NAME: u32 = 1 << (BASE + 3);
    pub(crate) const EXTENDED: u32 = 1 << (BASE + 4);
    pub(crate) const SPAWN_PENDING: u32 = 1 << (BASE + 5);
    pub(crate) const SPAWN_MONITOR: u32 = 1 << (BASE + 6);
    pub(crate) const SPAWN_LINK: u32 = 1 << (BASE + 7);
    pub(crate) const SPAWN_ABANDONED: u32 = 1 << (BASE + 8);
    pub(crate) const SPAWN_NO_SMSG: u32 = 1 << (BASE + 9);
    pub(crate) const SPAWN_NO_EMSG: u32 = 1 << (BASE + 10);
    pub(crate) const TAG: u32 = 1 << (BASE + 11);
    pub(crate) const PRIO_ML: u32 = 1 << (BASE + 12);
    pub(crate) const PRIO_ALIAS: u32 = 1 << (BASE + 13);
    pub(crate) const SPAWN_LINK_PRIO: u32 = 1 << (BASE + 14);
    /// The monitor key is a PID reference; its creator is the other pid in `MonitorData`.
    pub(crate) const PID_REF: u32 = 1 << (BASE + 15);
    /// `ERTS_ML_FLGS_SPAWN` (erl_monitor_link.h): the flags of a pending distributed spawn.
    pub(crate) const SPAWNS: u32 = SPAWN_PENDING
        | SPAWN_MONITOR
        | SPAWN_LINK
        | SPAWN_ABANDONED
        | SPAWN_NO_SMSG
        | SPAWN_NO_EMSG
        | SPAWN_LINK_PRIO;
    /// Flags a holder may not change: the container state and the half's identity.
    pub(crate) const RESERVED: u32 = TYPE_MASK | TARGET | IN_TABLE;
}

/// `ERTS_ML_TPFLG_RED`: the colour bit kept in the low bit of the parent word.
const RED: usize = 1;

/// Tree links (`ErtsMonLnkTreeNode`): parent pointer and colour, right, left.
#[repr(C)]
#[derive(Clone, Copy)]
struct TreeLinks {
    parent: usize,
    right: Option<NodePtr>,
    left: Option<NodePtr>,
}

/// List links (`ErtsMonLnkListNode`).
#[repr(C)]
#[derive(Clone, Copy)]
struct ListLinks {
    next: Option<NodePtr>,
    prev: Option<NodePtr>,
}

/// The container links of a node: a node is in at most one tree or list at a time.
#[repr(C)]
union NodeLinks {
    tree: TreeLinks,
    list: ListLinks,
}

/// One monitor half or link (`ErtsMonLnkNode`).
#[repr(C)]
pub(crate) struct MonLnkNode {
    node: NodeLinks,
    /// `other.item`: the far end as an `Eterm` word (internal pid or port, boxed external pid,
    /// node name atom, ...), or the immediate reason of a queued monitor-down signal.
    other: Term,
    /// Offset from the start of the containing structure to this node.
    offset: u16,
    /// Offset from this node to its key.
    key_offset: u16,
    flags: u32,
}

impl MonLnkNode {
    fn new(other: Term, offset: usize, key_offset: usize, flags: u32) -> Self {
        Self {
            node: NodeLinks {
                tree: TreeLinks {
                    parent: 0,
                    right: None,
                    left: None,
                },
            },
            other,
            offset: u16::try_from(offset).expect("node offset fits"),
            key_offset: u16::try_from(key_offset).expect("key offset fits"),
            flags,
        }
    }
}

/// Order of keys in a tree (erts `ml_cmp_keys` for the key kinds this tree holds).
pub(crate) trait KeyOrder {
    /// The key as stored in a node.
    type Key: Copy;
    /// What callers look a node up by.
    type Id: Copy;

    fn from_id(id: Self::Id) -> Self::Key;
    fn compare(left: Self::Key, right: Self::Key) -> Ordering;
}

/// The inline reference-number bytes compared by `ml_cmp_keys`'s `sys_memcmp`.
#[repr(transparent)]
#[derive(Clone, Copy)]
pub(crate) struct ReferenceKey([u8; 3 * std::mem::size_of::<u32>()]);

impl ReferenceKey {
    fn from_id(id: u64) -> Self {
        let words = arinsal_sched::unique::ordinary_ref_words(id);
        let mut bytes = [0; 3 * std::mem::size_of::<u32>()];
        for (index, word) in words.into_iter().enumerate() {
            bytes[index * 4..index * 4 + 4].copy_from_slice(&word.to_ne_bytes());
        }
        Self(bytes)
    }

    fn id(self) -> u64 {
        let words = std::array::from_fn(|index| {
            u32::from_ne_bytes(self.0[index * 4..index * 4 + 4].try_into().unwrap())
        });
        arinsal_sched::unique::ordinary_ref_key(words)
    }
}

/// The ordinary or pid reference thing copied into `ErtsMonitorDataHeap.ref_heap`
/// (`ErtsORefThing` / `ErtsPRefThing`): a pid reference carries its creator in `num[3..5]`.
// Port of erts/emulator/beam/erl_term.h (ERTS_REF_THING_HEADER, ERTS_PID_REF_THING_HEADER,
// ERTS_ORDINARY_REF_MARKER, write_pid_ref_thing), OTP-29.1.1.
#[repr(C)]
#[derive(Clone, Copy)]
struct InlineReference {
    header: u64,
    marker: u32,
    numbers: ReferenceKey,
    /// `num[3]`, `num[4]` of a pid reference: the low and high halves of the creator pid.
    pid: [u32; 2],
}

/// References compare as erts compares internal references: `ml_cmp_keys` uses `sys_memcmp` on
/// the ordinary reference number words (`internal_non_magic_ref_thing_numbers`).
pub(crate) struct ReferenceOrder;

impl KeyOrder for ReferenceOrder {
    type Key = ReferenceKey;
    type Id = u64;

    /// Port of erts/emulator/beam/erl_monitor_link.c (`ml_cmp_keys`), OTP-29.1.1: compare the
    /// inline reference-number bytes in the same order as `sys_memcmp`.
    #[inline(always)]
    fn from_id(id: u64) -> Self::Key {
        ReferenceKey::from_id(id)
    }

    #[inline(always)]
    fn compare(left: Self::Key, right: Self::Key) -> Ordering {
        left.0.cmp(&right.0)
    }
}

/// Link keys: the `Eterm` word at the far end (internal pid, internal port, boxed external
/// pid), ordered as `ml_cmp_keys` orders them.
pub(crate) struct PidOrder;

impl KeyOrder for PidOrder {
    type Key = Term;
    type Id = Term;

    #[inline(always)]
    fn from_id(id: Term) -> Self::Key {
        id
    }

    /// Port of erts/emulator/beam/erl_monitor_link.c:91 (ml_cmp_keys), OTP-29.1.1: equal words
    /// are equal; two immediates compare by `_TAG_IMMED1_MASK` tag (pid < port), then by
    /// word; an immediate sorts before a boxed key; two boxed keys compare by contents.
    #[inline(always)]
    fn compare(left: Self::Key, right: Self::Key) -> Ordering {
        let (left, right) = (left.word(), right.word());
        if left == right {
            return Ordering::Equal;
        }
        match (left & 3 == 3, right & 3 == 3) {
            (true, true) => (left & 0xf).cmp(&(right & 0xf)).then(left.cmp(&right)),
            (true, false) => Ordering::Less,
            (false, true) => Ordering::Greater,
            (false, false) => external_keys_cmp(left, right),
        }
    }
}

/// `ml_cmp_keys` of two boxed external pid keys, off the internal-key path.
#[cold]
#[inline(never)]
fn external_keys_cmp(left: u64, right: u64) -> Ordering {
    arinsal_term::raw::compare_external_pid_keys(
        raw::external_link_key(left),
        raw::external_link_key(right),
    )
}

/// A handle that owns one node.
pub(crate) trait NodeHandle: Sized {
    /// Key order of the trees holding this kind of node.
    type Order: KeyOrder;
    /// Give up ownership of the node to a container.
    fn into_node(self) -> NodePtr;
    /// Take ownership of a node a container held, which came from `into_node` of this type.
    fn from_node(node: ContainedNode<Self>) -> Self;
}

/// A node taken out of a container, to be turned back into its handle type.
pub(crate) struct ContainedNode<H> {
    node: NodePtr,
    _handle: PhantomData<H>,
}

/// Read a node's key through its key offset (`ml_get_key`).
fn node_key<K: Copy>(node: NodePtr) -> K {
    // SAFETY: `node` points to a live node inside the allocation it was created in, with the
    // full provenance of that allocation; `key_offset` was set at creation to the distance from
    // the node to a `u64` key in the same allocation that is never written after creation.
    unsafe {
        let key_offset = (*node.as_ptr()).key_offset as usize;
        node.as_ptr()
            .cast::<u8>()
            .add(key_offset)
            .cast::<K>()
            .read()
    }
}

fn node_flags(node: NodePtr) -> u32 {
    // SAFETY: `node` is live and only the process that owns it reads or writes its flags.
    unsafe { (*node.as_ptr()).flags }
}

fn set_node_flags(node: NodePtr, flags: u32) {
    // SAFETY: as in `node_flags`; the caller holds exclusive access to the node.
    unsafe { (*node.as_ptr()).flags = flags }
}

fn node_other(node: NodePtr) -> Term {
    // SAFETY: as in `node_flags`.
    unsafe { (*node.as_ptr()).other }
}

/// The containing structure of a node (`erts_ml_node_to_main_struct__`).
fn node_to_main(node: NodePtr) -> NonNull<u8> {
    // SAFETY: `offset` is the distance from the start of the containing allocation to the node,
    // set at creation, and `node` carries that allocation's provenance.
    unsafe {
        let offset = (*node.as_ptr()).offset as usize;
        NonNull::new_unchecked(node.as_ptr().cast::<u8>().sub(offset))
    }
}

// Tree link accessors (`ERTS_RBT_GET_*` / `ERTS_RBT_SET_*` of erl_monitor_link.c). Every node
// passed here is in the tree the caller holds exclusively, so its links are the tree links.

fn tree_links(node: NodePtr) -> TreeLinks {
    // SAFETY: see the comment above the tree link accessors.
    unsafe { (*node.as_ptr()).node.tree }
}

fn tree_links_mut<'a>(node: NodePtr) -> &'a mut TreeLinks {
    // SAFETY: see the comment above the tree link accessors; no other reference to these links
    // is alive while the tree operation that holds the returned one runs.
    unsafe { &mut (*node.as_ptr()).node.tree }
}

fn parent(node: NodePtr) -> Option<NodePtr> {
    NonNull::new((tree_links(node).parent & !RED) as *mut MonLnkNode)
}

fn set_parent(node: NodePtr, parent: Option<NodePtr>) {
    let links = tree_links_mut(node);
    links.parent = (links.parent & RED) | parent.map_or(0, |parent| parent.as_ptr() as usize);
}

fn left(node: NodePtr) -> Option<NodePtr> {
    tree_links(node).left
}

fn right(node: NodePtr) -> Option<NodePtr> {
    tree_links(node).right
}

fn set_left(node: NodePtr, child: Option<NodePtr>) {
    tree_links_mut(node).left = child;
}

fn set_right(node: NodePtr, child: Option<NodePtr>) {
    tree_links_mut(node).right = child;
}

fn is_red(node: NodePtr) -> bool {
    tree_links(node).parent & RED != 0
}

fn is_black(node: Option<NodePtr>) -> bool {
    node.is_none_or(|node| !is_red(node))
}

fn set_red(node: NodePtr) {
    tree_links_mut(node).parent |= RED;
}

fn set_black(node: NodePtr) {
    tree_links_mut(node).parent &= !RED;
}

fn color(node: NodePtr) -> usize {
    tree_links(node).parent & RED
}

fn set_color(node: NodePtr, color: usize) {
    let links = tree_links_mut(node);
    links.parent = (links.parent & !RED) | color;
}

/// A red-black tree of monitor or link nodes (`ERTS_P_MONITORS`, `ERTS_P_LINKS`).
pub(crate) struct MonLnkTree<H: NodeHandle> {
    root: Option<NodePtr>,
    _handles: PhantomData<H>,
}

// SAFETY: the tree owns its nodes as the handles it took in did; it is as `Send` as they are.
unsafe impl<H: NodeHandle + Send> Send for MonLnkTree<H> {}

impl<H: NodeHandle> Default for MonLnkTree<H> {
    fn default() -> Self {
        Self {
            root: None,
            _handles: PhantomData,
        }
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
    pub(crate) fn is_empty(&self) -> bool {
        self.root.is_none()
    }

    /// `mon_lnk_rbt_lookup`.
    // Port of erts/emulator/beam/erl_rbtree.h:1252 (`mon_lnk_rbt_lookup`), OTP-29.1.1.
    #[inline]
    fn lookup_node(&self, key: <H::Order as KeyOrder>::Key) -> Option<NodePtr> {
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
    fn lookup_create_node(
        &mut self,
        key: <H::Order as KeyOrder>::Key,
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
            return (node, false);
        }

        let node = create().into_node();
        debug_assert!(H::Order::compare(key, node_key(node)) == Ordering::Equal);
        debug_assert_eq!(node_flags(node) & node_flag::IN_TABLE, 0);
        *tree_links_mut(node) = TreeLinks {
            parent: 0,
            right: None,
            left: None,
        };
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
    fn replace_node(&mut self, x: NodePtr, y: NodePtr) {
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
        let key = node_key::<<H::Order as KeyOrder>::Key>(n);
        *tree_links_mut(n) = TreeLinks {
            parent: 0,
            right: None,
            left: None,
        };
        let Some(mut x) = self.root else {
            set_black(n);
            self.root = Some(n);
            return None;
        };
        let p = loop {
            let order = H::Order::compare(key, node_key(x));
            if lookup && order == Ordering::Equal {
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
        None
    }

    /// `ml_rbt_insert`: the key must not be in the tree.
    // Port of erts/emulator/beam/erl_monitor_link.c:329 (`ml_rbt_insert`), OTP-29.1.1.
    pub(crate) fn insert(&mut self, handle: H) {
        let node = handle.into_node();
        debug_assert_eq!(node_flags(node) & node_flag::IN_TABLE, 0);
        debug_assert!(
            self.lookup_node(node_key::<<H::Order as KeyOrder>::Key>(node))
                .is_none()
        );
        self.insert_aux(node, false);
        set_node_flags(node, node_flags(node) | node_flag::IN_TABLE);
    }

    /// `ml_rbt_lookup_insert`: insert unless the key is present; then the handle comes back.
    pub(crate) fn lookup_insert(&mut self, handle: H) -> Result<(), H> {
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
    fn delete_node(&mut self, z: NodePtr) {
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
            set_black(x);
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
    }

    /// `erts_monitor_tree_delete` / `erts_link_tree_delete` of the node with `key`.
    pub(crate) fn remove(&mut self, key: <H::Order as KeyOrder>::Id) -> Option<H> {
        let node = self.lookup_node(H::Order::from_id(key))?;
        self.delete_node(node);
        set_node_flags(node, node_flags(node) & !node_flag::IN_TABLE);
        Some(H::from_node(ContainedNode {
            node,
            _handle: PhantomData,
        }))
    }

    /// Port of erts/emulator/beam/erl_monitor_link.c (`erts_monitor_tree_lookup`,
    /// `erts_monitor_tree_delete`), OTP-29.1.1: delete the node found by the reference lookup.
    pub(crate) fn remove_if(
        &mut self,
        key: <H::Order as KeyOrder>::Id,
        predicate: impl FnOnce(u32) -> bool,
    ) -> Result<Option<H>, u32> {
        let Some(node) = self.lookup_node(H::Order::from_id(key)) else {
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
    fn iter_nodes(&self) -> impl Iterator<Item = NodePtr> {
        let mut node = self.root.map(first_postorder);
        std::iter::from_fn(move || {
            let current = node?;
            node = next_postorder(current);
            Some(current)
        })
    }

    /// `erts_monitor_tree_foreach_delete` / `erts_link_tree_foreach_delete`: empty the tree,
    /// handing out its nodes in foreach order.
    // Port of erts/emulator/beam/erl_monitor_link.c (mon_lnk_rbt_foreach_delete), OTP-29.1.1:
    // the tree is detached and walked in place; the next node is found before the current one
    // is handed out, so the caller may release it.
    pub(crate) fn drain(&mut self) -> TreeDrain<H> {
        TreeDrain {
            next: self.root.take().map(first_postorder),
            _handles: PhantomData,
        }
    }
}

fn first_postorder(mut node: NodePtr) -> NodePtr {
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

fn next_postorder(node: NodePtr) -> Option<NodePtr> {
    let parent = parent(node)?;
    match right(parent).filter(|child| *child != node) {
        Some(child) => Some(first_postorder(child)),
        None => Some(parent),
    }
}

/// The nodes of a detached tree in foreach order ([`MonLnkTree::drain`]). Nodes not taken
/// when it is dropped are released as their handles.
pub(crate) struct TreeDrain<H: NodeHandle> {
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

/// A doubly linked circular list of monitor target halves (`ERTS_P_LT_MONITORS`).
pub(crate) struct MonitorList<I: MonitorDataPart, O: MonitorDataPart, S = ()> {
    first: Option<NodePtr>,
    _handles: PhantomData<Monitor<I, O, S>>,
}

// SAFETY: as for `MonLnkTree`, the list owns its nodes as the handles it took in did.
unsafe impl<I: MonitorDataPart + Send + Sync, O: MonitorDataPart + Send, S: Send> Send
    for MonitorList<I, O, S>
{
}

impl<I: MonitorDataPart, O: MonitorDataPart, S> Default for MonitorList<I, O, S> {
    fn default() -> Self {
        Self {
            first: None,
            _handles: PhantomData,
        }
    }
}

impl<I: MonitorDataPart, O: MonitorDataPart, S> Drop for MonitorList<I, O, S> {
    fn drop(&mut self) {
        for handle in self.drain() {
            drop(handle);
        }
    }
}

fn list_links(node: NodePtr) -> ListLinks {
    // SAFETY: the node is in the list the caller holds exclusively, so its links are list links.
    unsafe { (*node.as_ptr()).node.list }
}

fn list_links_mut<'a>(node: NodePtr) -> &'a mut ListLinks {
    // SAFETY: as in `list_links`; no other reference to these links is alive meanwhile.
    unsafe { &mut (*node.as_ptr()).node.list }
}

impl<I: MonitorDataPart, O: MonitorDataPart, S> MonitorList<I, O, S> {
    #[cfg(test)]
    pub(crate) fn is_empty(&self) -> bool {
        self.first.is_none()
    }

    /// `erts_ml_dl_list_insert__`: append before the first node.
    pub(crate) fn insert(&mut self, monitor: Monitor<I, O, S>) {
        debug_assert!(monitor.view().is_target());
        let ml = monitor.into_node();
        debug_assert_eq!(node_flags(ml) & node_flag::IN_TABLE, 0);
        match self.first {
            None => {
                *list_links_mut(ml) = ListLinks {
                    next: Some(ml),
                    prev: Some(ml),
                };
                self.first = Some(ml);
            }
            Some(first) => {
                let last = list_links(first).prev.expect("circular list");
                *list_links_mut(ml) = ListLinks {
                    next: Some(first),
                    prev: Some(last),
                };
                list_links_mut(first).prev = Some(ml);
                list_links_mut(last).next = Some(ml);
            }
        }
        set_node_flags(ml, node_flags(ml) | node_flag::IN_TABLE);
    }

    /// `erts_ml_dl_list_delete__`.
    fn delete_node(&mut self, ml: NodePtr) {
        let links = list_links(ml);
        let next = links.next.expect("circular list");
        if next == ml {
            self.first = None;
        } else {
            let prev = links.prev.expect("circular list");
            if self.first == Some(ml) {
                self.first = Some(next);
            }
            list_links_mut(prev).next = Some(next);
            list_links_mut(next).prev = Some(prev);
        }
        set_node_flags(ml, node_flags(ml) & !node_flag::IN_TABLE);
    }

    /// Take the target half of `origin`'s monitor out of this list, if it is here (the
    /// demonitor and monitor-down paths of erts reach `&mdp->u.target` through the data).
    pub(crate) fn remove_target_of(
        &mut self,
        origin: &Monitor<I, O, S>,
    ) -> Option<Monitor<I, O, S>> {
        let data = MonitorData::<I, O, S>::from_node(origin.node);
        let target = data.target_node();
        if node_flags(target) & node_flag::IN_TABLE == 0 {
            return None;
        }
        self.delete_node(target);
        Some(Monitor::from_node(ContainedNode {
            node: target,
            _handle: PhantomData,
        }))
    }

    fn nodes(&self) -> smallvec::SmallVec<[NodePtr; 4]> {
        let mut nodes = smallvec::SmallVec::new();
        if let Some(first) = self.first {
            let mut node = first;
            loop {
                nodes.push(node);
                node = list_links(node).next.expect("circular list");
                if node == first {
                    break;
                }
            }
        }
        nodes
    }

    /// The target halves in list order (`erts_monitor_list_foreach`).
    pub(crate) fn iter(&self) -> impl Iterator<Item = MonitorRef<'_, I, O, S>> {
        self.nodes().into_iter().map(|node| MonitorRef {
            node,
            _monitor: PhantomData,
        })
    }

    /// `erts_monitor_list_foreach_delete`: empty the list in list order.
    // Port of erts/emulator/beam/erl_monitor_link.c (erts_monitor_list_foreach_delete),
    // OTP-29.1.1: the list is detached and walked in place, the next node read before the
    // current one is handed out.
    pub(crate) fn drain(&mut self) -> ListDrain<I, O, S> {
        ListDrain {
            next: self.first.take(),
            first: None,
            _handles: PhantomData,
        }
    }
}

/// The halves of a detached monitor list in list order ([`MonitorList::drain`]). Halves not
/// taken when it is dropped are released.
pub(crate) struct ListDrain<I: MonitorDataPart, O: MonitorDataPart, S = ()> {
    next: Option<NodePtr>,
    /// The first node handed out; the walk ends when the circle comes back to it.
    first: Option<NodePtr>,
    _handles: PhantomData<Monitor<I, O, S>>,
}

impl<I: MonitorDataPart, O: MonitorDataPart, S> Iterator for ListDrain<I, O, S> {
    type Item = Monitor<I, O, S>;

    fn next(&mut self) -> Option<Monitor<I, O, S>> {
        let node = self.next?;
        let first = *self.first.get_or_insert(node);
        let following = list_links(node).next.expect("circular list");
        self.next = (following != first).then_some(following);
        set_node_flags(node, node_flags(node) & !node_flag::IN_TABLE);
        Some(Monitor::from_node(ContainedNode {
            node,
            _handle: PhantomData,
        }))
    }
}

impl<I: MonitorDataPart, O: MonitorDataPart, S> Drop for ListDrain<I, O, S> {
    fn drop(&mut self) {
        for _ in self.by_ref() {}
    }
}

/// Both halves of one monitor in one allocation (`ErtsMonitorData`). `info` is shared by both
/// halves and never changes; `origin_state` belongs to the origin half and is reached only
/// through it.
///
/// The allocation is a `MONITOR` fix_alloc block whose in-payload strong count is erts' `refc`:
/// each held half owns one count, as does a half in transit as a monitor or demonitor signal.
#[repr(C)]
pub struct MonitorData<I: MonitorDataPart, O: MonitorDataPart, S = ()> {
    /// The halves are written by the process that holds each of them while the other process
    /// may read the shared fields, so they are interior-mutable.
    origin: UnsafeCell<MonLnkNode>,
    target: UnsafeCell<MonLnkNode>,
    /// The copied ordinary reference thing (`ErtsMonitorDataHeap.ref_heap`).
    reference: InlineReference,
    /// References held by both halves and any in-flight signal (`ErtsMonitorData.refc`).
    reference_count: AtomicU32,
    info: std::mem::ManuallyDrop<I>,
    origin_state: UnsafeCell<std::mem::ManuallyDrop<O>>,
    _signal: PhantomData<fn() -> S>,
}

/// Monitor-owned values whose remaining resources are released by `erts_monitor_destroy__`.
pub trait MonitorDataPart {
    /// Release resources owned by a monitor part; common process monitor values are empty.
    fn release(&mut self);

    /// Storage flags required to release this part as `erts_monitor_destroy__` does.
    fn monitor_flags(&self) -> u32 {
        0
    }

    /// Bytes this part keeps outside the monitor block: the extended data `erts_monitor_size`
    /// adds for an `ERTS_ML_FLG_EXTENDED` monitor.
    fn extended_bytes(&self) -> usize {
        0
    }
}

impl<T: Copy> MonitorDataPart for T {
    #[inline(always)]
    fn release(&mut self) {}
}

// Port of erts/emulator/beam/erl_monitor_link.c:1113 (`erts_monitor_destroy__`), OTP-29.1.1:
// plain monitor blocks are freed directly; only tag/extended storage needs resource cleanup.
impl<I: MonitorDataPart, O: MonitorDataPart, S> Drop for MonitorData<I, O, S> {
    fn drop(&mut self) {
        let flags = self.origin.get_mut().flags;
        if flags & (node_flag::EXTENDED | node_flag::TAG) != 0 {
            self.info.release();
        }
        if flags & node_flag::TYPE_MASK == node_type::MONITOR_DIST_PORT {
            self.origin_state.get_mut().release();
        }
    }
}

/// A signal value that a monitor half in transit stands for. The target half is the monitor
/// signal, the origin half the demonitor signal; both are made when the receiver takes them
/// out of its queue (erl_proc_sig_queue.c, handle_incoming reads the `ErtsMonitor` itself).
pub(crate) trait HalfSignal<I: MonitorDataPart, O: MonitorDataPart>:
    arinsal_term::message::SignalHost + Sized
{
    /// The signal of `data`'s `target` or origin half, which owns the in-flight reference.
    fn from_half(
        data: arinsal_alloc::typed::FixAllocArc<MonitorData<I, O, Self>>,
        target: bool,
        down: bool,
    ) -> Self;

    /// Value made when a link allocation's signal header is taken for disposal.
    fn from_link_signal(header: NonNull<u8>) -> Self;

    /// Value made when a queued unlink operation is materialised for disposal.
    fn from_unlink_signal(id: u64, ack: bool) -> Self;
}

/// `ErtsSigUnlinkOp`: the node header (`next`, tag word, sender), `mlenoffs` and the unlink id.
// Port of erts/emulator/beam/erl_proc_sig_queue.h (ErtsNonMsgSignal, ErtsSigUnlinkOp), OTP-29.1.1.
#[repr(C)]
struct UnlinkOpData {
    next: Option<NonNull<u8>>,
    tag: usize,
    from: Term,
    message_offsets: isize,
    id: u64,
}

/// Unique owner of a `SIG_DATA` unlink operation while it is outside a signal queue.
pub(crate) struct UnlinkOp {
    header: NonNull<u8>,
}

const UNLINK_OP_WORDS: usize =
    std::mem::size_of::<UnlinkOpData>().div_ceil(std::mem::size_of::<u64>());
const _: () = assert!(std::mem::size_of::<UnlinkOpData>() == 5 * std::mem::size_of::<u64>());

impl UnlinkOp {
    /// Allocate and queue the `ErtsSigUnlinkOp` itself, with its operation marker in the tag.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c
    // (erts_proc_sig_make_unlink_op, erts_proc_sig_send_unlink), OTP-29.1.1.
    pub(crate) fn signal<I: MonitorDataPart, O: MonitorDataPart, S>(
        from: arinsal_sched::Pid,
        id: u64,
        ack: bool,
    ) -> arinsal_sched::OwnedSignal<S>
    where
        S: HalfSignal<I, O>,
    {
        let mut block = arinsal_alloc::typed::AllocBlock::new(
            arinsal_alloc::typed::ErtsAlcType::SIG_DATA,
            UNLINK_OP_WORDS,
        )
        .expect("short-lived unlink signal allocation");
        let op = block.as_mut_ptr().cast::<UnlinkOpData>();
        // SAFETY: the allocator returned aligned storage for `UNLINK_OP_WORDS`; this writes the
        // exact `ErtsSigUnlinkOp` header before transferring ownership to the queue node.
        unsafe {
            op.write(UnlinkOpData {
                next: None,
                tag: 0,
                from: from.into(),
                message_offsets: 0,
                id,
            });
        }
        let header = block.into_raw();
        Self { header }.into_signal::<I, O, S>(from, ack)
    }

    /// Take an unlink operation directly from its popped queue node.
    pub(crate) fn take_signal<S: arinsal_term::message::SignalHost>(
        signal: arinsal_sched::OwnedSignal<S>,
    ) -> Option<(Self, arinsal_sched::Pid, u64, bool)> {
        let tag = signal.tag();
        let ack = match sigtag::op(tag) {
            sigtag::OP_UNLINK if sigtag::is_host(tag) => false,
            sigtag::OP_UNLINK_ACK if sigtag::is_host(tag) => true,
            _ => return None,
        };
        let header = signal.into_raw().cast::<u8>();
        let op = Self { header };
        let (from, id) = op.read_fields();
        Some((op, from, id, ack))
    }

    /// Forward the same operation allocation as the unlink acknowledgement.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c (erts_proc_sig_send_unlink_ack), OTP-29.1.1.
    pub(crate) fn into_ack_signal<I: MonitorDataPart, O: MonitorDataPart, S>(
        self,
        from: arinsal_sched::Pid,
    ) -> arinsal_sched::OwnedSignal<S>
    where
        S: HalfSignal<I, O>,
    {
        self.into_signal::<I, O, S>(from, true)
    }

    fn into_signal<I: MonitorDataPart, O: MonitorDataPart, S>(
        self,
        from: arinsal_sched::Pid,
        ack: bool,
    ) -> arinsal_sched::OwnedSignal<S>
    where
        S: HalfSignal<I, O>,
    {
        let header = self.header;
        std::mem::forget(self);
        let op = if ack {
            sigtag::OP_UNLINK_ACK
        } else {
            sigtag::OP_UNLINK
        };
        arinsal_sched::OwnedSignal::host_node(
            header,
            sigtag::make_tag(op, sigtag::TYPE_UNDEFINED, 0),
            from.into(),
        )
    }

    /// The signal of a queued unlink operation of `tag` sent by `from`, made when it is taken
    /// out for disposal; the operation is freed.
    ///
    /// # Safety
    ///
    /// `header` must point to the live allocation passed to [`Self::signal`] and must be taken
    /// only once after its queue ownership ends.
    pub(crate) unsafe fn take_host<I: MonitorDataPart, O: MonitorDataPart, S>(
        tag: usize,
        header: NonNull<u8>,
    ) -> S
    where
        S: HalfSignal<I, O>,
    {
        let op = Self { header };
        let (_, id) = op.read_fields();
        drop(op);
        S::from_unlink_signal(id, sigtag::op(tag) == sigtag::OP_UNLINK_ACK)
    }

    fn read_fields(&self) -> (arinsal_sched::Pid, u64) {
        let op = self.header.cast::<UnlinkOpData>();
        // SAFETY: `header` is a live `UnlinkOp` allocation transferred by `signal`; queue
        // ownership has ended or the caller owns this unique handle.
        unsafe {
            (
                arinsal_sched::Pid::from_term((*op.as_ptr()).from)
                    .expect("an unlink operation has a pid sender"),
                (*op.as_ptr()).id,
            )
        }
    }
}

impl Drop for UnlinkOp {
    fn drop(&mut self) {
        // SAFETY: this allocation was transferred by `AllocBlock::into_raw` and is unique here.
        drop(unsafe {
            arinsal_alloc::typed::AllocBlock::from_raw(
                self.header,
                arinsal_alloc::typed::ErtsAlcType::SIG_DATA,
                UNLINK_OP_WORDS,
            )
        });
    }
}

// SAFETY: each half's node and the origin state are only touched through the one handle that
// holds that half (a `Monitor`, a tree or list entry, or a queued signal), and the rest is atomics or the immutable `info`; so the data may be
// shared between the two processes that hold its halves.
unsafe impl<I: MonitorDataPart + Send + Sync, O: MonitorDataPart + Send, S: Send> Sync
    for MonitorData<I, O, S>
{
}
// SAFETY: as above; moving the data moves the `info` and origin state with it.
unsafe impl<I: MonitorDataPart + Send + Sync, O: MonitorDataPart + Send, S: Send> Send
    for MonitorData<I, O, S>
{
}

impl<I: MonitorDataPart, O: MonitorDataPart, S> MonitorData<I, O, S> {
    /// The data of a monitor node, borrowed for as long as one of its halves is held.
    fn from_node_impl<'a>(
        node: NodePtr,
        adopt: bool,
    ) -> (&'a Self, Option<arinsal_alloc::typed::FixAllocArc<Self>>) {
        let data = node_to_main(node).cast::<Self>();
        // SAFETY: monitor nodes are created only by `Monitor::create`, inside a `MonitorData`
        // of this type, with `offset` pointing back to its start. The data lives while either
        // half is held, and the caller holds one. `adopt` is true only when a tree returns the
        // reference transferred by `Monitor::into_node`; shared fields use interior mutability.
        unsafe {
            let value = data.as_ref();
            let owner = adopt.then(|| arinsal_alloc::typed::FixAllocArc::from_raw(data));
            (value, owner)
        }
    }

    fn from_node<'a>(node: NodePtr) -> &'a Self {
        Self::from_node_impl(node, false).0
    }

    fn owner_from_node(node: NodePtr) -> arinsal_alloc::typed::FixAllocArc<Self> {
        Self::from_node_impl(node, true)
            .1
            .expect("a monitor tree node transfers one fix_alloc owner")
    }

    fn node_of(data: *const Self, target: bool) -> NodePtr {
        // SAFETY: `data` points to a live `MonitorData`; this only forms a pointer to one of its
        // fields, keeping the provenance of the whole allocation.
        let node = unsafe {
            if target {
                std::ptr::addr_of!((*data).target)
            } else {
                std::ptr::addr_of!((*data).origin)
            }
        };
        NonNull::new(node.cast_mut().cast()).expect("field pointer is not null")
    }

    fn target_node(&self) -> NodePtr {
        Self::node_of(self, true)
    }

    /// The originating pid in the target half, until it becomes a monitor-down signal.
    pub(crate) fn origin_id(&self) -> Term {
        // SAFETY: `other` is written when the halves are created and never changes.
        unsafe { (*self.target.get()).other }
    }

    /// Queue the monitor half itself as its signal node, as `erts_proc_sig_send_monitor` and
    /// `erts_proc_sig_send_demonitor` do: `ERTS_SIG_Q_OP_MONITOR` for a target half,
    /// `ERTS_SIG_Q_OP_DEMONITOR` for an origin half, sent by `from`.
    pub(crate) fn half_signal(
        this: Monitor<I, O, S>,
        from: Term,
    ) -> arinsal_term::message::OwnedSignal<S>
    where
        S: HalfSignal<I, O>,
    {
        let op = if this.view().is_target() {
            sigtag::OP_MONITOR
        } else {
            sigtag::OP_DEMONITOR
        };
        Self::half_signal_with_tag(this, op, from, None)
    }

    /// Queue the target half as the immediate `noproc` monitor-down signal.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c (erts_proc_sig_send_monitor_down), OTP-29.1.1.
    pub(crate) fn half_down_signal(
        this: Monitor<I, O, S>,
        from: Term,
        reason: Term,
    ) -> Result<arinsal_term::message::OwnedSignal<S>, Monitor<I, O, S>>
    where
        S: HalfSignal<I, O>,
    {
        if !this.view().is_target() {
            return Err(this);
        }
        Ok(Self::half_signal_with_tag(
            this,
            sigtag::OP_MONITOR_DOWN,
            from,
            Some(reason),
        ))
    }

    /// The handle is the only owner of its half (erts: the `ErtsMonitor` is either in a tree,
    /// in a signal queue or being handled), so queueing it needs no state change on the data:
    /// its reference moves into the signal node.
    fn half_signal_with_tag(
        this: Monitor<I, O, S>,
        op: u32,
        from: Term,
        down_reason: Option<Term>,
    ) -> arinsal_term::message::OwnedSignal<S>
    where
        S: HalfSignal<I, O>,
    {
        if let Some(reason) = down_reason {
            raw::set_other(this.node, reason);
        }
        let Monitor { node, _data } = this;
        let header = node.cast::<u8>();
        let _ = _data.into_raw();
        arinsal_term::message::OwnedSignal::host_node(
            header,
            sigtag::make_tag(op, sigtag::TYPE_MON_PROC, 0),
            from,
        )
    }

    /// Rebuild the specific half owned by a signal that was taken from its queue.
    pub(crate) fn from_signal(
        data: arinsal_alloc::typed::FixAllocArc<Self>,
        target: bool,
    ) -> Monitor<I, O, S> {
        Monitor {
            node: Self::node_of(data.as_ptr(), target),
            _data: data,
        }
    }

    /// The signal of a half queued by [`MonitorData::half_signal`], made when it is taken out;
    /// the half goes to the signal. A link allocation queued by [`MonitorData::link_signal`]
    /// shares this path.
    ///
    /// # Safety
    ///
    /// `header` is the node of a half queued by `half_signal` or `link_signal` for this data
    /// type with this `tag`, not used again.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c (erts_proc_sig_handle_incoming), OTP-29.1.1.
    pub(crate) unsafe fn take_host(tag: usize, header: NonNull<u8>) -> S
    where
        S: HalfSignal<I, O>,
    {
        let node = header.cast::<MonLnkNode>();
        let op = sigtag::op(tag);
        if op == sigtag::OP_LINK {
            return S::from_link_signal(header);
        }
        // SAFETY: the node is the half's, in a live `MonitorData` that the signal's reference
        // keeps; `offset` points back to its start. The container links are reset to the state
        // a fresh half has, as the queue header overlaid them.
        let (data, target) = unsafe {
            let offset = usize::from((*node.as_ptr()).offset);
            let target = (*node.as_ptr()).flags & node_flag::TARGET != 0;
            (*node.as_ptr()).node = NodeLinks {
                tree: TreeLinks {
                    parent: 0,
                    right: None,
                    left: None,
                },
            };
            let data = NonNull::new_unchecked(header.as_ptr().sub(offset).cast::<Self>());
            (arinsal_alloc::typed::FixAllocArc::from_raw(data), target)
        };
        S::from_half(data, target, op == sigtag::OP_MONITOR_DOWN)
    }

    /// Queue a local link allocation as the link signal of `from`.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c (erts_proc_sig_send_link), OTP-29.1.1.
    pub(crate) fn link_signal(link: Link, from: Term) -> arinsal_term::message::OwnedSignal<S>
    where
        S: HalfSignal<I, O>,
    {
        arinsal_term::message::OwnedSignal::host_node(
            link.into_signal_header(),
            sigtag::make_tag(sigtag::OP_LINK, sigtag::TYPE_LNK_PROC, 0),
            from,
        )
    }

    /// Take a queued monitor or demonitor half back from its intrusive signal node.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c (erts_proc_sig_handle_incoming), OTP-29.1.1.
    pub(crate) fn take_signal_half(
        signal: arinsal_term::message::OwnedSignal<S>,
    ) -> Option<Monitor<I, O, S>>
    where
        S: HalfSignal<I, O>,
    {
        let tag = signal.tag();
        if !sigtag::is_host(tag) {
            return None;
        }
        let target = match sigtag::op(tag) {
            sigtag::OP_MONITOR => true,
            sigtag::OP_DEMONITOR => false,
            _ => return None,
        };
        let header = signal.into_raw().cast::<u8>();
        let node = header.cast::<MonLnkNode>();
        // SAFETY: the host-overlaid signal owns this monitor half; its node is not used again after it is
        // taken from the queue, and the offset identifies the shared allocation's start.
        let data = unsafe {
            let offset = usize::from((*node.as_ptr()).offset);
            (*node.as_ptr()).node = NodeLinks {
                tree: TreeLinks {
                    parent: 0,
                    right: None,
                    left: None,
                },
            };
            let data = NonNull::new_unchecked(header.as_ptr().sub(offset).cast::<Self>());
            arinsal_alloc::typed::FixAllocArc::from_raw(data)
        };
        // erts takes the node out of the queue and inserts it without any atomic operation on
        // it: the signal's reference becomes the handle's.
        Some(Monitor {
            node: Self::node_of(data.as_ptr(), target),
            _data: data,
        })
    }
}

impl<I: MonitorDataPart, O: MonitorDataPart, S> arinsal_alloc::typed::FixAllocRefCount
    for MonitorData<I, O, S>
{
    const ALLOCATION_TYPE: arinsal_alloc::typed::ErtsAlcType =
        arinsal_alloc::typed::ErtsAlcType::MONITOR;

    fn reference_count(&self) -> &AtomicU32 {
        &self.reference_count
    }
}

/// One half of a monitor, owned by the process that holds it (`ErtsMonitor`).
pub struct Monitor<I: MonitorDataPart, O: MonitorDataPart, S = ()> {
    node: NodePtr,
    _data: arinsal_alloc::typed::FixAllocArc<MonitorData<I, O, S>>,
}

/// The identity in a monitor key, including the creator stored by a PID reference.
#[derive(Clone, Copy)]
pub(crate) struct MonitorReference {
    pub(crate) id: u64,
    flags: u32,
}

impl MonitorReference {
    pub(crate) fn ordinary(id: u64) -> Self {
        Self { id, flags: 0 }
    }

    pub(crate) fn pid_ref(id: u64) -> Self {
        Self {
            id,
            flags: node_flag::PID_REF,
        }
    }

    pub(crate) fn is_pid_ref(self) -> bool {
        self.flags & node_flag::PID_REF != 0
    }

    // Port of erts/emulator/beam/erl_monitor_link.h (ERTS_ML_STATE_ALIAS_*), OTP-29.1.1.
    pub(crate) fn with_alias_mode(mut self, mode: crate::proc_create::AliasMode) -> Self {
        self.flags |= match mode {
            crate::proc_create::AliasMode::ExplicitUnalias => node_flag::STATE_ALIAS_UNALIAS,
            crate::proc_create::AliasMode::Demonitor => node_flag::STATE_ALIAS_DEMONITOR,
            crate::proc_create::AliasMode::ReplyDemonitor => node_flag::STATE_ALIAS_ONCE,
        };
        self
    }

    // Port of erts/emulator/beam/erl_monitor_link.h (ERTS_ML_FLG_PRIO_ALIAS), OTP-29.1.1.
    pub(crate) fn with_alias_priority(mut self) -> Self {
        self.flags |= node_flag::PRIO_ALIAS;
        self
    }

    /// `ERTS_ML_FLG_PRIO_ML` (erts_monitor_opts `priority`): the DOWN is a priority message.
    pub(crate) fn with_prio_ml(mut self) -> Self {
        self.flags |= node_flag::PRIO_ML;
        self
    }
}

// SAFETY: a half is moved between processes only as a whole; the data it shares with the other
// half is `Sync` (see `MonitorData`).
unsafe impl<I: MonitorDataPart + Send + Sync, O: MonitorDataPart + Send, S: Send> Send
    for Monitor<I, O, S>
{
}

impl<I: MonitorDataPart, O: MonitorDataPart, S> NodeHandle for Monitor<I, O, S> {
    type Order = ReferenceOrder;

    fn into_node(self) -> NodePtr {
        let node = self.node;
        std::mem::forget(self);
        node
    }

    fn from_node(node: ContainedNode<Self>) -> Self {
        Self {
            node: node.node,
            _data: MonitorData::owner_from_node(node.node),
        }
    }
}

impl<I: MonitorDataPart, O: MonitorDataPart, S> Monitor<I, O, S> {
    /// `erts_monitor_create`: both halves of a new monitor. The origin half's `other` is the
    /// target, the target half's `other` the origin.
    pub(crate) fn create(
        kind: u32,
        reference: MonitorReference,
        origin: Term,
        target: Term,
        flags: u32,
        info: I,
        origin_state: O,
    ) -> (Self, Self) {
        Self::create_at(
            None,
            kind,
            reference,
            origin,
            target,
            flags,
            info,
            origin_state,
        )
    }

    /// [`Monitor::create`] allocating on the creating scheduler's allocator index `ix`
    /// (`esdp->no`) when the caller has it, else on the thread's.
    // Port of erts/emulator/beam/erl_monitor_link.c:856 (`erts_monitor_create`), OTP-29.1.1.
    #[allow(clippy::too_many_arguments)] // `erts_monitor_create` takes the same set.
    pub(crate) fn create_at(
        ix: Option<usize>,
        kind: u32,
        reference: MonitorReference,
        origin: Term,
        target: Term,
        flags: u32,
        info: I,
        origin_state: O,
    ) -> (Self, Self) {
        debug_assert!(kind <= node_type::MONITOR_ALIAS);
        debug_assert_eq!(flags & node_flag::RESERVED, 0);
        let mut data_flags = flags | info.monitor_flags() | origin_state.monitor_flags();
        if matches!(
            kind,
            node_type::MONITOR_DIST_PROC
                | node_type::MONITOR_DIST_PORT
                | node_type::MONITOR_RESOURCE
                | node_type::MONITOR_NODE
                | node_type::MONITOR_NODES
        ) || (matches!(kind, node_type::MONITOR_PROC | node_type::MONITOR_PORT)
            && data_flags & node_flag::NAME != 0)
        {
            data_flags |= node_flag::EXTENDED;
        }
        let origin_flags = data_flags | reference.flags;
        let target_flags = data_flags | (reference.flags & node_flag::PID_REF);
        let key_offset =
            offset_of!(MonitorData<I, O, S>, reference) + offset_of!(InlineReference, numbers);
        let origin_offset = offset_of!(MonitorData<I, O, S>, origin);
        let target_offset = offset_of!(MonitorData<I, O, S>, target);
        let owner_ix = ix.unwrap_or_else(arinsal_alloc::instances::thread_alloc_ix);
        let (origin_owner, target_owner) = raw::create_monitor_pair(
            owner_ix,
            reference.id,
            reference.is_pid_ref().then_some(origin),
            target,
            origin,
            kind | origin_flags,
            kind | target_flags | node_flag::TARGET,
            u16::try_from(origin_offset).expect("monitor origin offset fits"),
            u16::try_from(target_offset).expect("monitor target offset fits"),
            u16::try_from(key_offset - origin_offset).expect("monitor origin key offset fits"),
            u16::try_from(key_offset - target_offset).expect("monitor target key offset fits"),
            info,
            origin_state,
        )
        .expect("the MONITOR fixed-size allocation must be available");
        (
            Self {
                node: MonitorData::node_of(origin_owner.as_ptr(), false),
                _data: origin_owner,
            },
            Self {
                node: MonitorData::node_of(target_owner.as_ptr(), true),
                _data: target_owner,
            },
        )
    }

    pub(crate) fn view(&self) -> MonitorRef<'_, I, O, S> {
        MonitorRef {
            node: self.node,
            _monitor: PhantomData,
        }
    }

    /// The origin pid stored in the target node, used to validate its signal sender.
    pub(crate) fn origin_id(&self) -> Term {
        MonitorData::<I, O, S>::from_node(self.node).origin_id()
    }

    /// `mon->flags |= flags` on this half only, as `mdp->origin.flags |= monitor_oflags` of a
    /// pending spawn request (dist.c erts_internal_dist_spawn_request_4).
    pub(crate) fn add_flags(&mut self, flags: u32) {
        debug_assert_eq!(flags & node_flag::RESERVED, 0);
        set_node_flags(self.node, node_flags(self.node) | flags);
    }

    #[cfg(test)]
    fn view_mut(&mut self) -> MonitorMut<'_, I, O, S> {
        MonitorMut {
            node: self.node,
            _monitor: PhantomData,
        }
    }

    /// The origin state; `None` on a target half.
    pub(crate) fn state(&self) -> Option<&O> {
        let view: MonitorRef<'_, I, O, S> = MonitorRef {
            node: self.node,
            _monitor: PhantomData,
        };
        view.origin_state()
    }

    #[cfg(test)]
    /// Whether `self` and `other` are the two halves of one monitor.
    pub(crate) fn is_other_half_of(&self, other: &Self) -> bool {
        self.node != other.node && node_to_main(self.node) == node_to_main(other.node)
    }

    /// Releases both halves after a local demonitor removed each from its owning table.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c (ERTS_SIG_Q_OP_DEMONITOR), OTP-29.1.1.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn release_both(origin: Self, target: Self) {
        debug_assert!(!origin.view().is_target());
        debug_assert!(target.view().is_target());
        let Self {
            _data: origin_data, ..
        } = origin;
        let Self {
            _data: target_data, ..
        } = target;
        arinsal_alloc::typed::FixAllocArc::release_pair(origin_data, target_data);
    }
}

/// A borrowed monitor half.
pub(crate) struct MonitorRef<'a, I: MonitorDataPart, O: MonitorDataPart, S = ()> {
    node: NodePtr,
    _monitor: PhantomData<&'a Monitor<I, O, S>>,
}

impl<I: MonitorDataPart, O: MonitorDataPart, S> Clone for MonitorRef<'_, I, O, S> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<I: MonitorDataPart, O: MonitorDataPart, S> Copy for MonitorRef<'_, I, O, S> {}

impl<'a, I: MonitorDataPart, O: MonitorDataPart, S> MonitorRef<'a, I, O, S> {
    pub(crate) fn kind(self) -> u32 {
        node_flags(self.node) & node_flag::TYPE_MASK
    }

    pub(crate) fn is_target(self) -> bool {
        node_flags(self.node) & node_flag::TARGET != 0
    }

    /// `other.item`: the far end.
    pub(crate) fn other(self) -> Term {
        node_other(self.node)
    }

    /// `erts_monitor_size(mon)`: this half's share of the monitor block and its extended data.
    // Port of erts/emulator/beam/erl_monitor_link.c:1205 (erts_monitor_size), OTP-29.1.1.
    pub(crate) fn size(self) -> usize {
        let data = MonitorData::<I, O, S>::from_node(self.node);
        let mut size = std::mem::size_of::<MonitorData<I, O, S>>() + data.info.extended_bytes();
        if !self.is_target() {
            // SAFETY: the view borrows the origin half, the only path to `origin_state`.
            size += unsafe { &*data.origin_state.get() }.extended_bytes();
        }
        size / data.reference_count.load(AtomicOrdering::Relaxed) as usize
    }

    pub(crate) fn reference(self) -> u64 {
        MonitorData::<I, O, S>::from_node(self.node)
            .reference
            .numbers
            .id()
    }

    pub(crate) fn reference_creator(self) -> Option<Term> {
        let node = node_flags(self.node);
        if node & node_flag::PID_REF == 0 {
            return None;
        }
        // pid_ref_thing_get_pid(mdp->ref): the creator stays in the copied reference, while
        // the target half's `other.item` becomes the DOWN reason once it is queued.
        let [low, high] = MonitorData::<I, O, S>::from_node(self.node).reference.pid;
        Some(Term::pid_from_pixdata(
            (u64::from(low) | (u64::from(high) << 32)) >> 4,
        ))
    }

    // Port of erts/emulator/beam/erl_monitor_link.h (ERTS_ML_STATE_ALIAS_*), OTP-29.1.1.
    pub(crate) fn alias_mode(self) -> Option<crate::proc_create::AliasMode> {
        match node_flags(self.node) & node_flag::STATE_ALIAS_MASK {
            node_flag::STATE_ALIAS_UNALIAS => Some(crate::proc_create::AliasMode::ExplicitUnalias),
            node_flag::STATE_ALIAS_DEMONITOR => Some(crate::proc_create::AliasMode::Demonitor),
            node_flag::STATE_ALIAS_ONCE => Some(crate::proc_create::AliasMode::ReplyDemonitor),
            _ => None,
        }
    }

    pub(crate) fn alias_priority(self) -> bool {
        node_flags(self.node) & node_flag::PRIO_ALIAS != 0
    }

    pub(crate) fn spawn_pending(self) -> bool {
        node_flags(self.node) & node_flag::SPAWN_PENDING != 0
    }

    /// `mon->flags`.
    pub(crate) fn flags(self) -> u32 {
        node_flags(self.node)
    }

    /// `ERTS_ML_FLG_PRIO_ML`: a priority monitor, its DOWN is a priority message.
    pub(crate) fn prio_ml(self) -> bool {
        node_flags(self.node) & node_flag::PRIO_ML != 0
    }

    pub(crate) fn info(self) -> &'a I {
        &MonitorData::<I, O, S>::from_node(self.node).info
    }

    /// The origin state; `None` on a target half.
    pub(crate) fn origin_state(self) -> Option<&'a O> {
        if self.is_target() {
            return None;
        }
        let data = MonitorData::<I, O, S>::from_node(self.node);
        // SAFETY: only the origin half reaches the origin state, and this view borrows it
        // shared, so no `&mut` to the state is alive.
        Some(unsafe { &**data.origin_state.get() })
    }
}

/// A mutably borrowed monitor half.
pub(crate) struct MonitorMut<'a, I: MonitorDataPart, O: MonitorDataPart, S = ()> {
    node: NodePtr,
    _monitor: PhantomData<&'a mut Monitor<I, O, S>>,
}

impl<'a, I: MonitorDataPart, O: MonitorDataPart, S> MonitorMut<'a, I, O, S> {
    /// The origin state; `None` on a target half.
    pub(crate) fn origin_state(self) -> Option<&'a mut O> {
        if node_flags(self.node) & node_flag::TARGET != 0 {
            return None;
        }
        let data = MonitorData::<I, O, S>::from_node(self.node);
        // SAFETY: only the origin half reaches the origin state, and this view borrows that
        // half exclusively.
        Some(unsafe { &mut **data.origin_state.get() })
    }

    /// `mon->flags = (mon->flags | set) & ~clear` on this half (bif.c spawn_request_abandon_1,
    /// erl_proc_sig_queue.c handle_dist_spawn_reply).
    pub(crate) fn update_flags(&mut self, set: u32, clear: u32) {
        debug_assert_eq!((set | clear) & node_flag::RESERVED, 0);
        set_node_flags(self.node, (node_flags(self.node) | set) & !clear);
    }

    /// The shared monitor data of this half.
    pub(crate) fn info(&self) -> &I {
        &MonitorData::<I, O, S>::from_node(self.node).info
    }

    // Port of erts/emulator/beam/bif.c (unalias_1), OTP-29.1.1.
    pub(crate) fn clear_alias_flags(&mut self) {
        let flags = node_flags(self.node) & !(node_flag::STATE_ALIAS_MASK | node_flag::PRIO_ALIAS);
        set_node_flags(self.node, flags);
    }
}

impl<I: MonitorDataPart, O: MonitorDataPart, S> MonLnkTree<Monitor<I, O, S>> {
    /// Look up, check the demonitor flags, and delete the found origin half as `bif.c` does.
    // Port of erts/emulator/beam/bif.c:437 (`demonitor`) and erl_monitor_link.c
    // (`erts_monitor_tree_lookup`, `erts_monitor_tree_delete`), OTP-29.1.1.
    pub(crate) fn remove_for_demonitor(
        &mut self,
        reference: u64,
    ) -> Result<Option<Monitor<I, O, S>>, u32> {
        let Some(node) = self.lookup_node(ReferenceOrder::from_id(reference)) else {
            return Ok(None);
        };
        let flags = node_flags(node);
        if flags & node_flag::TYPE_MASK == node_type::MONITOR_ALIAS {
            return Err(flags);
        }
        if flags & node_flag::SPAWN_PENDING != 0 {
            return Ok(None);
        }
        self.delete_node(node);
        set_node_flags(node, node_flags(node) & !node_flag::IN_TABLE);
        Ok(Some(Monitor::from_node(ContainedNode {
            node,
            _handle: PhantomData,
        })))
    }

    /// Take the target half of `origin`'s monitor out of this tree, if it is here: the
    /// `ERTS_MON_TYPE_DIST_PROC` case of a demonitor signal carrying the origin half.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c:6229
    // (`erts_proc_sig_handle_incoming`, ERTS_SIG_Q_OP_DEMONITOR), OTP-29.1.1.
    pub(crate) fn remove_target_of(
        &mut self,
        origin: &Monitor<I, O, S>,
    ) -> Option<Monitor<I, O, S>> {
        let data = MonitorData::<I, O, S>::from_node(origin.node);
        let target = data.target_node();
        if node_flags(target) & node_flag::IN_TABLE == 0 {
            return None;
        }
        self.delete_node(target);
        set_node_flags(target, node_flags(target) & !node_flag::IN_TABLE);
        Some(Monitor::from_node(ContainedNode {
            node: target,
            _handle: PhantomData,
        }))
    }

    /// `erts_monitor_tree_lookup`.
    pub(crate) fn get(&self, reference: u64) -> Option<MonitorRef<'_, I, O, S>> {
        self.lookup_node(ReferenceOrder::from_id(reference))
            .map(|node| MonitorRef {
                node,
                _monitor: PhantomData,
            })
    }

    pub(crate) fn get_mut(&mut self, reference: u64) -> Option<MonitorMut<'_, I, O, S>> {
        self.lookup_node(ReferenceOrder::from_id(reference))
            .map(|node| MonitorMut {
                node,
                _monitor: PhantomData,
            })
    }

    /// The origin state of the origin half with `reference`; `None` when there is none or the
    /// node with that key is a target half.
    pub(crate) fn get_state(&self, reference: u64) -> Option<&O> {
        self.get(reference)?.origin_state()
    }

    pub(crate) fn get_state_mut(&mut self, reference: u64) -> Option<&mut O> {
        let mut entry = self.get_mut(reference)?;
        entry.clear_alias_flags();
        entry.origin_state()
    }

    /// Port of erts/emulator/beam/erl_monitor_link.c:710 (`erts_monitor_tree_foreach`), OTP-29.1.1.
    pub(crate) fn iter(&self) -> impl Iterator<Item = MonitorRef<'_, I, O, S>> {
        self.iter_nodes().map(|node| MonitorRef {
            node,
            _monitor: PhantomData,
        })
    }
}

/// A local link (`ErtsILink`): one `ERTS_ALC_T_LINK` block owned by whoever holds the link
/// (a link tree or a signal queue), without a reference count.
// Port of erts/emulator/beam/erl_monitor_link.h (ErtsILink), OTP-29.1.1.
#[repr(C)]
struct ILink {
    link: MonLnkNode,
    /// The id of the unlink operation in progress, 0 when none.
    unlinking: u64,
}

/// `ERTS_ALC_T_LINK`, as the fix_alloc type parameter of [`ILink`] blocks.
const ILINK_ALC_TYPE: u8 = arinsal_alloc::typed::ErtsAlcType::LINK.number() as u8;

/// Distribution state attached to an external link or monitor (`ErtsMonLnkDist`): the
/// connection the dist half was inserted in, or the dead-dist record of a link made while the
/// node was not alive or not connected.
pub(crate) struct MonLnkDist {
    /// `nodename`: the node name atom index.
    pub(crate) nodename: u32,
    /// `connection_id`; `!0` until a connection sets it.
    pub(crate) connection_id: u32,
    /// `mtx` and what it protects.
    state: std::sync::Mutex<MonLnkDistState>,
}

/// The fields of `ErtsMonLnkDist` under `mtx`.
struct MonLnkDistState {
    /// `alive`.
    alive: bool,
    /// `links`: a circular list of dist halves, each owning one reference to its `ELink`.
    links: Option<NodePtr>,
    /// `monitors`: a circular list of monitor halves held by the connection, each owning one
    /// reference to its `MonitorData`.
    monitors: Option<NodePtr>,
    /// `orig_name_monitors`: the origin halves of monitors by name, a tree keyed by reference.
    orig_name_monitors: Option<NodePtr>,
    /// `dist_pend_spawn_exit`: target halves of the pending-spawn monitors of exiting parents,
    /// and records of spawn results that reached no parent, a tree keyed by reference.
    dist_pend_spawn_exit: Option<NodePtr>,
}

// SAFETY: the list nodes are dist halves of `ELink`s whose shared fields are atomic or
// immutable; they are reached only under the mutex.
unsafe impl Send for MonLnkDistState {}

impl std::fmt::Debug for MonLnkDist {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MonLnkDist")
            .field("nodename", &self.nodename)
            .field("connection_id", &self.connection_id)
            .finish_non_exhaustive()
    }
}

impl MonLnkDist {
    /// Port of erts/emulator/beam/erl_monitor_link.c (erts_mon_link_dist_create), OTP-29.1.1.
    pub(crate) fn new(nodename: u32) -> Self {
        Self::with_connection(nodename, !0)
    }

    /// `erts_mon_link_dist_create` followed by `mld->connection_id = dep->connection_id`
    /// (erl_node_tables.c, erts_set_dist_entry_pending).
    pub(crate) fn with_connection(nodename: u32, connection_id: u32) -> Self {
        Self {
            nodename,
            connection_id,
            state: std::sync::Mutex::new(MonLnkDistState {
                alive: true,
                links: None,
                monitors: None,
                orig_name_monitors: None,
                dist_pend_spawn_exit: None,
            }),
        }
    }

    /// The dead-dist record of a monitor made while the node is not alive or not connected.
    // Port of erts/emulator/beam/erl_monitor_link.c (erts_monitor_set_dead_dist), OTP-29.1.1.
    pub(crate) fn dead(nodename: u32) -> Self {
        let dist = Self::new(nodename);
        dist.lock().alive = false;
        dist
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, MonLnkDistState> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// `mld->alive`.
    #[cfg(test)]
    pub(crate) fn is_alive(&self) -> bool {
        self.lock().alive
    }

    /// Port of erts/emulator/beam/dist.c (con_monitor_link_seq_cleanup, the links state),
    /// OTP-29.1.1: mark the connection dead and take its link list, in list order.
    pub(crate) fn take_links(&self) -> Vec<Link> {
        let mut state = self.lock();
        state.alive = false;
        let mut links = Vec::new();
        if let Some(first) = state.links.take() {
            let mut node = first;
            loop {
                let next = list_links(node).next.expect("circular list");
                set_node_flags(node, node_flags(node) & !node_flag::IN_TABLE);
                links.push(Link { node });
                if next == first {
                    break;
                }
                node = next;
            }
        }
        links
    }

    /// Port of erts/emulator/beam/erl_monitor_link.h (erts_monitor_dist_insert), OTP-29.1.1:
    /// put a monitor half into the connection unless it is dead, in which case the half comes
    /// back. An origin half by name goes into `orig_name_monitors`, any other into `monitors`.
    pub(crate) fn monitor_insert<I: MonitorDataPart, O: MonitorDataPart, S>(
        &self,
        monitor: Monitor<I, O, S>,
    ) -> Result<(), Monitor<I, O, S>> {
        let mut state = self.lock();
        if !state.alive {
            return Err(monitor);
        }
        if node_flags(monitor.node) & (node_flag::NAME | node_flag::TARGET) == node_flag::NAME {
            let mut tree = MonLnkTree::<Monitor<I, O, S>> {
                root: state.orig_name_monitors.take(),
                _handles: PhantomData,
            };
            tree.insert(monitor);
            state.orig_name_monitors = tree.root.take();
        } else {
            let node = monitor.into_node();
            dl_list_insert(&mut state.monitors, node);
            set_node_flags(node, node_flags(node) | node_flag::IN_TABLE);
        }
        Ok(())
    }

    /// Port of erts/emulator/beam/erl_monitor_link.h (erts_monitor_dist_delete), OTP-29.1.1,
    /// on the other half of `monitor`: when the connection is alive and holds that half, it
    /// comes out and passes to the caller.
    pub(crate) fn monitor_delete_other<I: MonitorDataPart, O: MonitorDataPart, S>(
        &self,
        monitor: &Monitor<I, O, S>,
    ) -> Option<Monitor<I, O, S>> {
        let data = MonitorData::<I, O, S>::from_node(monitor.node);
        let other = MonitorData::<I, O, S>::node_of(data, !monitor.view().is_target());
        let mut state = self.lock();
        let flags = node_flags(other);
        if !state.alive || flags & node_flag::IN_TABLE == 0 {
            return None;
        }
        if flags & (node_flag::NAME | node_flag::TARGET) == node_flag::NAME {
            let mut tree = MonLnkTree::<Monitor<I, O, S>> {
                root: state.orig_name_monitors.take(),
                _handles: PhantomData,
            };
            tree.delete_node(other);
            state.orig_name_monitors = tree.root.take();
        } else {
            dl_list_delete(&mut state.monitors, other);
        }
        set_node_flags(other, flags & !node_flag::IN_TABLE);
        Some(Monitor::from_node(ContainedNode {
            node: other,
            _handle: PhantomData,
        }))
    }

    /// `erts_monitor_tree_lookup` and `erts_monitor_tree_delete` of `orig_name_monitors`
    /// under `mtx`, when the connection is alive (dist.c DOP_DEMONITOR_P by name).
    pub(crate) fn name_monitor_remove<I: MonitorDataPart, O: MonitorDataPart, S>(
        &self,
        reference: u64,
    ) -> Option<Monitor<I, O, S>> {
        let mut state = self.lock();
        if !state.alive {
            return None;
        }
        let mut tree = MonLnkTree::<Monitor<I, O, S>> {
            root: state.orig_name_monitors.take(),
            _handles: PhantomData,
        };
        let monitor = tree.remove(reference);
        state.orig_name_monitors = tree.root.take();
        monitor
    }

    /// Run `f` on `dist_pend_spawn_exit` under `mtx` when the connection is alive (`None`
    /// otherwise): the tree operations of dist.c erts_dist_pend_spawn_exit_parent_setup,
    /// erts_dist_pend_spawn_exit_parent_wait, erts_dist_pend_spawn_exit_delete and
    /// dist_pend_spawn_exit_save_child_result.
    pub(crate) fn with_pend_spawn_exit<I: MonitorDataPart, O: MonitorDataPart, S, R>(
        &self,
        f: impl FnOnce(&mut MonLnkTree<Monitor<I, O, S>>) -> R,
    ) -> Option<R> {
        let mut state = self.lock();
        if !state.alive {
            return None;
        }
        let mut tree = MonLnkTree::<Monitor<I, O, S>> {
            root: state.dist_pend_spawn_exit.take(),
            _handles: PhantomData,
        };
        let result = f(&mut tree);
        state.dist_pend_spawn_exit = tree.root.take();
        Some(result)
    }

    /// Port of erts/emulator/beam/dist.c (con_monitor_link_seq_cleanup, the
    /// dist_pend_spawn_exit state), OTP-29.1.1: take the tree of a connection that went down
    /// (`alive` is already false), in its foreach order.
    pub(crate) fn take_pend_spawn_exit<I: MonitorDataPart, O: MonitorDataPart, S>(
        &self,
    ) -> Vec<Monitor<I, O, S>> {
        let mut state = self.lock();
        debug_assert!(!state.alive);
        let mut tree = MonLnkTree::<Monitor<I, O, S>> {
            root: state.dist_pend_spawn_exit.take(),
            _handles: PhantomData,
        };
        tree.drain().collect()
    }

    /// Port of erts/emulator/beam/dist.c (con_monitor_link_seq_cleanup, the monitors and
    /// orig_name_monitors states), OTP-29.1.1: mark the connection dead and take its monitor
    /// halves, the list in list order, then the name tree in its foreach order.
    pub(crate) fn take_monitors<I: MonitorDataPart, O: MonitorDataPart, S>(
        &self,
    ) -> Vec<Monitor<I, O, S>> {
        let mut state = self.lock();
        state.alive = false;
        let mut monitors = Vec::new();
        if let Some(first) = state.monitors.take() {
            let mut node = first;
            loop {
                let next = list_links(node).next.expect("circular list");
                set_node_flags(node, node_flags(node) & !node_flag::IN_TABLE);
                monitors.push(Monitor::from_node(ContainedNode {
                    node,
                    _handle: PhantomData,
                }));
                if next == first {
                    break;
                }
                node = next;
            }
        }
        let mut tree = MonLnkTree::<Monitor<I, O, S>> {
            root: state.orig_name_monitors.take(),
            _handles: PhantomData,
        };
        monitors.extend(tree.drain());
        monitors
    }
}

/// `erts_ml_dl_list_insert__`: append `node` before the first node of a circular list.
fn dl_list_insert(first: &mut Option<NodePtr>, node: NodePtr) {
    match *first {
        None => {
            *list_links_mut(node) = ListLinks {
                next: Some(node),
                prev: Some(node),
            };
            *first = Some(node);
        }
        Some(head) => {
            let last = list_links(head).prev.expect("circular list");
            *list_links_mut(node) = ListLinks {
                next: Some(head),
                prev: Some(last),
            };
            list_links_mut(head).prev = Some(node);
            list_links_mut(last).next = Some(node);
        }
    }
}

/// `erts_ml_dl_list_delete__`.
fn dl_list_delete(first: &mut Option<NodePtr>, node: NodePtr) {
    let links = list_links(node);
    let next = links.next.expect("circular list");
    if next == node {
        *first = None;
    } else {
        let prev = links.prev.expect("circular list");
        if *first == Some(node) {
            *first = Some(next);
        }
        list_links_mut(prev).next = Some(next);
        list_links_mut(next).prev = Some(prev);
    }
}

/// An external link (`ErtsELink`): both halves in one allocation shared by reference count.
#[repr(C)]
struct ELink {
    /// `ld.proc`: held in the process link tree, keyed by the external pid.
    proc_half: MonLnkNode,
    /// `ld.dist`: held by the dist entry; its other item is the local pid.
    dist_half: MonLnkNode,
    /// `ld.refc`.
    reference_count: AtomicU32,
    /// `dist`.
    dist: Option<std::sync::Arc<MonLnkDist>>,
    /// `unlinking`.
    unlinking: u64,
    /// `heap`: the key of `proc_half`.
    heap: arinsal_term::raw::InlineExternalPid,
}

/// A link half owned by the process at one end, or by a dist entry (`ErtsLink`): one node of
/// an `ErtsILink` (local link) or of an `ErtsELink` (external link, `ERTS_ML_FLG_EXTENDED`).
pub(crate) struct Link {
    node: NodePtr,
}

// SAFETY: a link node holds plain data and is moved between processes only as a whole; the
// two halves of an external link share only their atomic reference count and immutable data.
unsafe impl Send for Link {}

impl Drop for Link {
    /// `erts_link_release`.
    #[inline]
    fn drop(&mut self) {
        if node_flags(self.node) & node_flag::EXTENDED != 0 {
            elink_release(self.node, 1);
        } else {
            // erts_link_internal_release: erts_free(ERTS_ALC_T_LINK, lnk). An unextended
            // link node is the first field of the `ILink` block `Link::create` allocated, and
            // this handle is its only owner; `ILink` holds no resources to drop.
            let _ = arinsal_alloc::typed::fix_free_payload_at(
                arinsal_alloc::typed::ErtsAlcType::LINK,
                node_to_main(self.node).as_ptr().cast(),
                std::mem::size_of::<ILink>(),
            );
        }
    }
}

impl NodeHandle for Link {
    type Order = PidOrder;

    fn into_node(self) -> NodePtr {
        let node = self.node;
        std::mem::forget(self);
        node
    }

    fn from_node(node: ContainedNode<Self>) -> Self {
        Self { node: node.node }
    }
}

impl Link {
    /// `erts_link_internal_create`: a link to `other`.
    pub(crate) fn create(kind: u32, other: Term, flags: u32) -> Self {
        debug_assert!((node_type::LINK_PROC..=node_type::LINK_DIST_PORT).contains(&kind));
        debug_assert_eq!(flags & node_flag::RESERVED, 0);
        debug_assert!(other.is_immed());
        // Port of erts/emulator/beam/erl_monitor_link.h (erts_link_internal_create):
        // erts_alloc(ERTS_ALC_T_LINK, sizeof(ErtsILink)), no reference count.
        let data = arinsal_alloc::typed::FixAllocBox::<ILink, ILINK_ALC_TYPE>::new_with(|| ILink {
            link: MonLnkNode::new(other, 0, offset_of!(MonLnkNode, other), kind | flags),
            unlinking: 0,
        })
        .expect("fixed-size link allocation");
        // The handle takes over the block; `Drop for Link` frees it.
        let main = NonNull::from(&*data);
        std::mem::forget(data);
        Self {
            node: main.cast::<MonLnkNode>(),
        }
    }

    /// Port of erts/emulator/beam/erl_monitor_link.c (erts_link_external_create), OTP-29.1.1:
    /// an external link from local process `this` to `other`. The first half (`ld.proc`) is
    /// keyed by `other` and goes into the process link tree; the second (`ld.dist`) has
    /// `this` as its other item and goes into the dist entry's link list.
    pub(crate) fn create_external(kind: u32, this: Term, other: Term) -> (Self, Self) {
        debug_assert!(kind == node_type::LINK_DIST_PROC || kind == node_type::LINK_DIST_PORT);
        debug_assert!(this.is_immed());
        let flags = node_flag::EXTENDED | kind;
        let (proc_half, dist_half) = raw::alloc_external_link(ELink {
            proc_half: MonLnkNode::new(
                Term::NON_VALUE,
                offset_of!(ELink, proc_half),
                offset_of!(MonLnkNode, other),
                flags,
            ),
            dist_half: MonLnkNode::new(
                this,
                offset_of!(ELink, dist_half),
                offset_of!(MonLnkNode, other),
                flags,
            ),
            reference_count: AtomicU32::new(2),
            dist: None,
            unlinking: 0,
            heap: arinsal_term::raw::InlineExternalPid::copy_from(other),
        });
        (Self { node: proc_half }, Self { node: dist_half })
    }

    /// Port of erts/emulator/beam/erl_monitor_link.h (erts_link_release_both), OTP-29.1.1.
    pub(crate) fn release_both(first: Self, second: Self) {
        debug_assert_eq!(node_to_main(first.node), node_to_main(second.node));
        let node = first.into_node();
        let _ = second.into_node();
        if node_flags(node) & node_flag::EXTENDED != 0 {
            elink_release(node, 2);
        } else {
            unreachable!("only an external link has two halves");
        }
    }

    /// Port of erts/emulator/beam/erl_monitor_link.h (erts_link_dist_insert), OTP-29.1.1:
    /// put this dist half into the connection's link list unless the connection is dead, in
    /// which case the half comes back.
    pub(crate) fn dist_insert(self, dist: &std::sync::Arc<MonLnkDist>) -> Result<(), Self> {
        let elink = elink_of(self.node).expect("dist insert of an external link");
        debug_assert_eq!(
            node_flags(self.node) & node_flag::TYPE_MASK,
            node_type::LINK_DIST_PROC
        );
        let mut state = dist.lock();
        if !state.alive {
            return Err(self);
        }
        // SAFETY: the dist half is not published yet, so nothing reads `dist` meanwhile.
        unsafe {
            debug_assert!((*elink.as_ptr()).dist.is_none());
            (*elink.as_ptr()).dist = Some(dist.clone());
        }
        let node = self.into_node();
        match state.links {
            None => {
                *list_links_mut(node) = ListLinks {
                    next: Some(node),
                    prev: Some(node),
                };
                state.links = Some(node);
            }
            Some(first) => {
                let last = list_links(first).prev.expect("circular list");
                *list_links_mut(node) = ListLinks {
                    next: Some(first),
                    prev: Some(last),
                };
                list_links_mut(first).prev = Some(node);
                list_links_mut(last).next = Some(node);
            }
        }
        set_node_flags(node, node_flags(node) | node_flag::IN_TABLE);
        Ok(())
    }

    /// `erts_link_dist_delete(erts_link_to_other(lnk))` on the proc half of an external link:
    /// whether the dist half left its connection's list now (or never had a connection), so
    /// that its reference passes to the caller.
    pub(crate) fn dist_delete_other(&self) -> bool {
        let elink = elink_of(self.node).expect("dist delete of an external link");
        // SAFETY: `dist` is written only before the dist half is published.
        let dist = unsafe { (*elink.as_ptr()).dist.as_ref() };
        let Some(dist) = dist else {
            return true;
        };
        // SAFETY: the dist half lives in the same allocation; this forms a field pointer.
        let node =
            unsafe { NonNull::new_unchecked(std::ptr::addr_of_mut!((*elink.as_ptr()).dist_half)) };
        let mut state = dist.lock();
        let delete = state.alive && node_flags(node) & node_flag::IN_TABLE != 0;
        if delete {
            let links = list_links(node);
            let next = links.next.expect("circular list");
            if next == node {
                state.links = None;
            } else {
                let prev = links.prev.expect("circular list");
                if state.links == Some(node) {
                    state.links = Some(next);
                }
                list_links_mut(prev).next = Some(next);
                list_links_mut(next).prev = Some(prev);
            }
            set_node_flags(node, node_flags(node) & !node_flag::IN_TABLE);
        }
        delete
    }

    /// Release the proc half of an external link after [`Link::dist_delete_other`]:
    /// `erts_link_release_both` when the dist half's reference came along, else
    /// `erts_link_release`.
    pub(crate) fn release_external(self, other_deleted: bool) {
        let node = self.into_node();
        elink_release(node, if other_deleted { 2 } else { 1 });
    }

    pub(crate) fn view(&self) -> LinkRef<'_> {
        LinkRef {
            node: self.node,
            _link: PhantomData,
        }
    }

    pub(crate) fn view_mut(&mut self) -> LinkMut<'_> {
        LinkMut {
            node: self.node,
            _link: PhantomData,
        }
    }

    /// Give this half's allocation to an intrusive signal queue.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c (erts_proc_sig_send_link), OTP-29.1.1.
    pub(crate) fn into_signal_header(self) -> NonNull<u8> {
        debug_assert_eq!(node_flags(self.node) & node_flag::EXTENDED, 0);
        self.into_node().cast()
    }

    /// Take back a link half whose tree links were overlaid by a signal queue header.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c (erts_proc_sig_handle_incoming), OTP-29.1.1.
    pub(crate) fn from_signal_header(header: NonNull<u8>) -> Self {
        Self::from_node(ContainedNode {
            node: header.cast(),
            _handle: PhantomData,
        })
    }
}

/// Drop `count` owners of the external link holding `node` (`erts_link_release`,
/// `erts_link_release_both`, `erts_link_destroy_elink__`).
#[cold]
#[inline(never)]
fn elink_release(node: NodePtr, count: u32) {
    let main = node_to_main(node).cast::<ELink>();
    // SAFETY: an extended link node lives in an `ELink`; the caller owns `count` halves.
    let old = unsafe { main.as_ref() }
        .reference_count
        .fetch_sub(count, AtomicOrdering::AcqRel);
    debug_assert!(old >= count);
    if old == count {
        raw::free_external_link(main);
    }
}

#[inline(always)]
fn ilink_unlinking(node: NodePtr) -> *mut u64 {
    if node_flags(node) & node_flag::EXTENDED != 0 {
        return elink_unlinking(node);
    }
    let main = node_to_main(node).cast::<ILink>();
    // SAFETY: unextended link nodes are created only by `Link::create` as the first field of
    // a live `ILink`; this only forms a pointer to its `unlinking` field.
    unsafe { std::ptr::addr_of_mut!((*main.as_ptr()).unlinking) }
}

/// `erts_link_to_elink(lnk)->unlinking`, off the local-link path.
#[cold]
#[inline(never)]
fn elink_unlinking(node: NodePtr) -> *mut u64 {
    let main = node_to_main(node).cast::<ELink>();
    // SAFETY: extended link nodes live in an `ELink`; this only forms a field pointer.
    unsafe { std::ptr::addr_of_mut!((*main.as_ptr()).unlinking) }
}

fn elink_of(node: NodePtr) -> Option<NonNull<ELink>> {
    (node_flags(node) & node_flag::EXTENDED != 0).then(|| node_to_main(node).cast::<ELink>())
}

/// A borrowed link.
#[derive(Clone, Copy)]
pub(crate) struct LinkRef<'a> {
    node: NodePtr,
    _link: PhantomData<&'a Link>,
}

impl<'a> LinkRef<'a> {
    #[cfg(test)]
    pub(crate) fn flags(self) -> u32 {
        node_flags(self.node)
    }

    pub(crate) fn other(self) -> Term {
        node_other(self.node)
    }

    /// The link type (`ERTS_LNK_TYPE_*`).
    pub(crate) fn kind(self) -> u32 {
        node_flags(self.node) & node_flag::TYPE_MASK
    }

    /// `ERTS_ML_FLG_PRIO_ML`: exit signals from the other end are priority messages.
    pub(crate) fn is_priority(self) -> bool {
        node_flags(self.node) & node_flag::PRIO_ML != 0
    }

    pub(crate) fn unlinking(self) -> u64 {
        // SAFETY: the view borrows the link, so the field is live and not written meanwhile.
        unsafe { ilink_unlinking(self.node).read() }
    }

    /// `erts_link_size(lnk)`: an internal link is one `ErtsLink`; an external link is its
    /// share of the `ErtsELink` block, the inline external pid included.
    // Port of erts/emulator/beam/erl_monitor_link.c:1589 (erts_link_size), OTP-29.1.1.
    pub(crate) fn size(self) -> usize {
        match elink_of(self.node) {
            None => std::mem::size_of::<MonLnkNode>(),
            Some(elink) => {
                // SAFETY: the view borrows the link, so its `ErtsELink` block is live.
                let refc = unsafe { elink.as_ref() }
                    .reference_count
                    .load(AtomicOrdering::Relaxed);
                std::mem::size_of::<ELink>() / refc as usize
            }
        }
    }

    /// `ERTS_ML_FLG_EXTENDED`: a half of an external link.
    pub(crate) fn is_external(self) -> bool {
        node_flags(self.node) & node_flag::EXTENDED != 0
    }

    /// The external pid of an external link (`erts_link_to_elink(lnk)->ld.proc.other.item`).
    pub(crate) fn external_pid(self) -> Option<Term> {
        // SAFETY: the view borrows the link; its inline heap is never written after creation.
        elink_of(self.node).map(|elink| unsafe { elink.as_ref() }.heap.term())
    }

    /// The local pid of an external link (`ld.dist.other.item`).
    pub(crate) fn external_local(self) -> Option<Term> {
        // SAFETY: as in `external_pid`.
        elink_of(self.node).map(|elink| unsafe { elink.as_ref().dist_half.other })
    }

    /// `elnk->dist`: the connection or dead-dist record of an external link.
    pub(crate) fn external_dist(self) -> Option<&'a MonLnkDist> {
        // SAFETY: as in `external_pid`; `dist` is written only through a `LinkMut`.
        elink_of(self.node).and_then(|elink| unsafe { (*elink.as_ptr()).dist.as_deref() })
    }
}

/// A mutably borrowed link.
pub(crate) struct LinkMut<'a> {
    node: NodePtr,
    _link: PhantomData<&'a mut Link>,
}

impl LinkMut<'_> {
    pub(crate) fn view(&self) -> LinkRef<'_> {
        LinkRef {
            node: self.node,
            _link: PhantomData,
        }
    }

    pub(crate) fn set_priority(&mut self, priority: bool) {
        let flags = node_flags(self.node) & !node_flag::PRIO_ML;
        let priority = if priority { node_flag::PRIO_ML } else { 0 };
        set_node_flags(self.node, flags | priority);
    }

    pub(crate) fn set_unlinking(&mut self, unlinking: u64) {
        // SAFETY: the view borrows the link exclusively, so nothing else reads the field.
        unsafe { ilink_unlinking(self.node).write(unlinking) }
    }

    /// Port of erts/emulator/beam/erl_monitor_link.c (erts_link_set_dead_dist), OTP-29.1.1.
    pub(crate) fn set_dead_dist(&mut self, nodename: u32) {
        let elink = elink_of(self.node).expect("dead dist on an external link");
        debug_assert_eq!(
            node_flags(self.node) & node_flag::TYPE_MASK,
            node_type::LINK_DIST_PROC
        );
        let dist = MonLnkDist::new(nodename);
        dist.lock().alive = false;
        // SAFETY: the view borrows this half exclusively; the other half is not yet
        // published, as erts sets dead dist before the link reaches a dist entry.
        unsafe {
            debug_assert!((*elink.as_ptr()).dist.is_none());
            (*elink.as_ptr()).dist = Some(std::sync::Arc::new(dist));
        }
    }
}

impl MonLnkTree<Link> {
    /// `erts_link_tree_lookup`.
    pub(crate) fn get(&self, other: Term) -> Option<LinkRef<'_>> {
        self.lookup_node(other).map(|node| LinkRef {
            node,
            _link: PhantomData,
        })
    }

    pub(crate) fn get_mut(&mut self, other: Term) -> Option<LinkMut<'_>> {
        self.lookup_node(other).map(|node| LinkMut {
            node,
            _link: PhantomData,
        })
    }

    /// Port of erts/emulator/beam/erl_monitor_link.c (erts_link_internal_tree_lookup_create),
    /// OTP-29.1.1: the link keyed by `other` and whether `create` had to build and insert it;
    /// one descent whether or not the link exists.
    pub(crate) fn lookup_create(
        &mut self,
        other: Term,
        create: impl FnOnce() -> Link,
    ) -> (LinkMut<'_>, bool) {
        let (node, created) = self.lookup_create_node(other, create);
        (
            LinkMut {
                node,
                _link: PhantomData,
            },
            created,
        )
    }

    /// `erts_link_tree_lookup` then `erts_link_tree_delete` of the node it found: the link
    /// keyed by `other` is deleted when `delete` accepts it, with one tree walk.
    // Port of erts/emulator/beam/erl_monitor_link.c (erts_link_tree_lookup,
    // erts_link_tree_delete), OTP-29.1.1, as used by erl_proc_sig_queue.c
    // (handle_unlink / handle_unlink_ack).
    pub(crate) fn delete_if(
        &mut self,
        other: Term,
        delete: impl FnOnce(LinkRef<'_>) -> bool,
    ) -> Option<Link> {
        let node = self.lookup_node(other)?;
        if !delete(LinkRef {
            node,
            _link: PhantomData,
        }) {
            return None;
        }
        self.delete_node(node);
        set_node_flags(node, node_flags(node) & !node_flag::IN_TABLE);
        Some(Link::from_node(ContainedNode {
            node,
            _handle: PhantomData,
        }))
    }

    /// `erts_link_tree_lookup` of an external pid key.
    pub(crate) fn get_external(&self, pid: Term) -> Option<LinkRef<'_>> {
        self.lookup_node(pid).map(|node| LinkRef {
            node,
            _link: PhantomData,
        })
    }

    pub(crate) fn get_external_mut(&mut self, pid: Term) -> Option<LinkMut<'_>> {
        self.lookup_node(pid).map(|node| LinkMut {
            node,
            _link: PhantomData,
        })
    }

    pub(crate) fn remove_external(&mut self, pid: Term) -> Option<Link> {
        self.remove(pid)
    }

    /// Port of erts/emulator/beam/erl_monitor_link.c (erts_link_external_tree_lookup_create),
    /// OTP-29.1.1: the link to `other`, created and inserted when missing. A created link
    /// comes back with its dist half, which the caller inserts into the dist entry or
    /// releases, as erts does with `&elnk->ld.dist`.
    pub(crate) fn lookup_create_external(
        &mut self,
        kind: u32,
        this: Term,
        other: Term,
    ) -> (LinkMut<'_>, Option<Link>) {
        let mut dist = None;
        let (node, _) = self.lookup_create_node(other, || {
            let (proc_half, dist_half) = Link::create_external(kind, this, other);
            dist = Some(dist_half);
            proc_half
        });
        (
            LinkMut {
                node,
                _link: PhantomData,
            },
            dist,
        )
    }

    /// Port of erts/emulator/beam/erl_monitor_link.c:1353 (`erts_link_tree_foreach`), OTP-29.1.1.
    pub(crate) fn iter(&self) -> impl Iterator<Item = LinkRef<'_>> {
        self.iter_nodes().map(|node| LinkRef {
            node,
            _link: PhantomData,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    /// The signal value of the monitor tests: a half in transit becomes a handle again.
    struct Half;

    impl arinsal_term::message::SignalHost for Half {
        unsafe fn take_host(_: usize, _: Term, _: NonNull<u8>) -> Self {
            unreachable!("monitor tests take halves with `take_signal_half`")
        }
    }

    impl HalfSignal<u32, u32> for Half {
        fn from_half(
            data: arinsal_alloc::typed::FixAllocArc<MonitorData<u32, u32, Self>>,
            target: bool,
            _: bool,
        ) -> Self {
            drop(MonitorData::from_signal(data, target));
            Half
        }

        fn from_link_signal(_: NonNull<u8>) -> Self {
            unreachable!("monitor tests do not materialize link signals")
        }

        fn from_unlink_signal(_: u64, _: bool) -> Self {
            unreachable!("monitor tests do not materialize unlink signals")
        }
    }

    type TestMonitor = Monitor<u32, u32>;

    fn black_height(node: Option<NodePtr>) -> usize {
        let Some(node) = node else { return 1 };
        let left_height = black_height(left(node));
        assert_eq!(
            left_height,
            black_height(right(node)),
            "equal black heights"
        );
        if is_red(node) {
            assert!(left(node).is_none_or(|child| !is_red(child)));
            assert!(right(node).is_none_or(|child| !is_red(child)));
        }
        for child in [left(node), right(node)].into_iter().flatten() {
            assert_eq!(parent(child), Some(node));
        }
        left_height + usize::from(!is_red(node))
    }

    fn check_tree<H: NodeHandle>(tree: &MonLnkTree<H>) {
        if let Some(root) = tree.root {
            assert!(!is_red(root));
            assert_eq!(parent(root), None);
        }
        black_height(tree.root);
    }

    fn next_random(state: &mut u64) -> u64 {
        *state ^= *state << 13;
        *state ^= *state >> 7;
        *state ^= *state << 17;
        *state
    }

    /// An internal pid word with permuted table data `pixdata`.
    fn pid(pixdata: u64) -> Term {
        Term::pid_from_pixdata(pixdata)
    }

    fn port(number: u64) -> Term {
        Term::port(number).unwrap()
    }

    fn external(heap: &mut arinsal_term::VecHeap, number: u32) -> Term {
        let name = arinsal_term::global_atoms()
            .intern("links@localhost")
            .unwrap();
        arinsal_term::TermBuilder::new(heap).external_pid(
            arinsal_term::Node::new(name, 3),
            number,
            0,
        )
    }

    #[test]
    fn external_links_share_the_link_tree_with_internal_ones() {
        let mut heap = arinsal_term::VecHeap::default();
        let mut tree = MonLnkTree::<Link>::default();
        for other in [5_u64, 1, 9] {
            tree.insert(Link::create(node_type::LINK_PROC, pid(other), 0));
        }
        let mut dist_halves = Vec::new();
        for number in [40_u32, 2, 17] {
            let (link, dist) = tree.lookup_create_external(
                node_type::LINK_DIST_PROC,
                pid(5),
                external(&mut heap, number),
            );
            assert!(link.view().is_external());
            dist_halves.push(dist.expect("created"));
        }
        check_tree(&tree);
        tree.insert(Link::create(node_type::LINK_PORT, port(4), 0));
        // A second lookup-create finds the link by an equal pid stored elsewhere.
        let probe = external(&mut heap, 17);
        let (found, dist) = tree.lookup_create_external(node_type::LINK_DIST_PROC, pid(5), probe);
        assert!(dist.is_none());
        assert!(arinsal_term::exact_eq(
            found.view().external_pid().unwrap(),
            probe
        ));
        assert_eq!(found.view().external_local(), Some(pid(5)));
        // ml_cmp_keys: internal pid < internal port < external pid, whatever the words.
        let order = tree
            .iter()
            .map(|link| link.is_external())
            .collect::<Vec<_>>();
        assert_eq!(order.iter().filter(|external| **external).count(), 3);
        assert_eq!(tree.iter_nodes().count(), 7);
        assert!(PidOrder::compare(port(4), probe).is_lt());
        assert!(PidOrder::compare(pid(1 << 59), port(0)).is_lt());
        assert!(PidOrder::compare(pid(1 << 59), probe).is_lt());
        assert!(PidOrder::compare(probe, pid(1)).is_gt());
        assert!(PidOrder::compare(pid(9), pid(5)).is_gt());
        assert!(tree.get(pid(9)).is_some_and(|link| !link.is_external()));
        assert!(tree.get(port(4)).is_some());
        assert!(tree.get(pid(4)).is_none());
        assert!(tree.get_external(external(&mut heap, 3)).is_none());
        let removed = tree
            .remove_external(external(&mut heap, 2))
            .expect("present");
        let dist = dist_halves.remove(1);
        Link::release_both(removed, dist);
        assert!(tree.get_external(external(&mut heap, 2)).is_none());
        check_tree(&tree);
        // The tree drops the proc halves; the dist halves are released on their own.
        drop(dist_halves);
    }

    #[test]
    fn dist_halves_enter_and_leave_the_connection_list() {
        let mut heap = arinsal_term::VecHeap::default();
        let mld = std::sync::Arc::new(MonLnkDist::with_connection(42, 7));
        let mut tree = MonLnkTree::<Link>::default();
        for number in [1_u32, 2, 3] {
            let (_, dist) = tree.lookup_create_external(
                node_type::LINK_DIST_PROC,
                pid(11),
                external(&mut heap, number),
            );
            assert!(dist.expect("created").dist_insert(&mld).is_ok());
        }
        // erts_link_dist_delete through the proc half: removed once, then not in the list.
        let link = tree
            .remove_external(external(&mut heap, 2))
            .expect("present");
        assert_eq!(
            link.view().external_dist().map(|d| d.connection_id),
            Some(7)
        );
        assert!(link.dist_delete_other());
        assert!(!link.dist_delete_other());
        link.release_external(true);
        // Connection down: the remaining dist halves come out in insertion order, and a
        // later delete through a proc half finds the connection dead.
        let taken = mld.take_links();
        let pids = taken
            .iter()
            .map(
                |half| match half.view().external_pid().and_then(Term::identity) {
                    Some(arinsal_term::Identity::Pid { index, .. }) => Some(index),
                    _ => None,
                },
            )
            .collect::<Vec<_>>();
        assert_eq!(pids, [Some(1), Some(3)]);
        assert!(!mld.is_alive());
        let link = tree
            .remove_external(external(&mut heap, 1))
            .expect("present");
        assert!(!link.dist_delete_other());
        link.release_external(false);
        let (_, dist) =
            tree.lookup_create_external(node_type::LINK_DIST_PROC, pid(11), external(&mut heap, 9));
        assert!(dist.expect("created").dist_insert(&mld).is_err());
        drop(taken);
    }

    /// bif.c link_opt `replace`: an unlinking link of an old connection is replaced in the
    /// tree by a fresh one inserted in the new connection; the old dist half leaves the old
    /// list, and a replacement on a dead connection gets a dead dist of its own.
    #[test]
    fn unlinking_link_of_an_old_connection_is_replaced() {
        let mut heap = arinsal_term::VecHeap::default();
        let remote = external(&mut heap, 5);
        let old = std::sync::Arc::new(MonLnkDist::with_connection(42, 1));
        let new = std::sync::Arc::new(MonLnkDist::with_connection(42, 2));
        let mut tree = MonLnkTree::<Link>::default();
        let (mut link, dist) =
            tree.lookup_create_external(node_type::LINK_DIST_PROC, pid(11), remote);
        link.set_unlinking(7);
        assert!(dist.expect("created").dist_insert(&old).is_ok());
        let (proc_half, dist_half) =
            Link::create_external(node_type::LINK_DIST_PROC, pid(11), remote);
        let replaced = tree.remove_external(remote).expect("present");
        let deleted = replaced.dist_delete_other();
        assert!(deleted);
        replaced.release_external(deleted);
        tree.insert(proc_half);
        assert!(dist_half.dist_insert(&new).is_ok());
        assert!(old.take_links().is_empty());
        let view = tree.get_external(remote).expect("replaced");
        assert_eq!(view.unlinking(), 0);
        assert_eq!(view.external_dist().map(|d| d.connection_id), Some(2));
        assert_eq!(new.take_links().len(), 1);
        // Not connected: the replacement carries a dead dist and its dist half is the one
        // the `noconnection` exit is built from.
        let other = external(&mut heap, 6);
        let (proc_half, mut dist_half) =
            Link::create_external(node_type::LINK_DIST_PROC, pid(11), other);
        dist_half.view_mut().set_dead_dist(42);
        tree.insert(proc_half);
        let view = dist_half.view();
        assert_eq!(view.external_dist().map(|d| d.connection_id), Some(!0));
        assert_eq!(view.external_local(), Some(pid(11)));
        drop(dist_half);
        let link = tree.remove_external(other).expect("present");
        assert!(!link.dist_delete_other());
        link.release_external(false);
    }

    #[test]
    fn dead_dist_and_unlinking_live_in_the_external_link() {
        let mut heap = arinsal_term::VecHeap::default();
        let remote = external(&mut heap, 1);
        let mut tree = MonLnkTree::<Link>::default();
        let (mut link, dist) =
            tree.lookup_create_external(node_type::LINK_DIST_PROC, pid(11), remote);
        link.set_dead_dist(42);
        link.set_unlinking(99);
        let mut dist = dist.expect("created");
        let view = dist.view();
        let mld = view.external_dist().expect("dead dist");
        assert_eq!(mld.nodename, 42);
        assert_eq!(mld.connection_id, !0);
        assert!(!mld.is_alive());
        assert_eq!(view.unlinking(), 99);
        dist.view_mut().set_unlinking(0);
        assert_eq!(tree.get_external(remote).expect("present").unlinking(), 0);
    }

    #[test]
    fn link_tree_matches_a_btree_map_under_random_inserts_and_removes() {
        use similar_asserts::assert_eq;

        let mut tree = MonLnkTree::<Link>::default();
        let mut model = BTreeMap::new();
        let mut state = 0x9E37_79B9_7F4A_7C15;
        for step in 0..20_000u64 {
            let key = next_random(&mut state) % 512;
            if next_random(&mut state).is_multiple_of(3) {
                let removed = tree.remove(pid(key)).map(|link| link.view().unlinking());
                assert_eq!(removed, model.remove(&key));
            } else {
                let existing = model.get(&key).copied();
                let (mut link, created) = tree.lookup_create(pid(key), || {
                    assert!(existing.is_none(), "create called for an existing key");
                    Link::create(node_type::LINK_PROC, pid(key), 0)
                });
                assert_eq!(created, existing.is_none());
                if created {
                    link.set_unlinking(step);
                    model.insert(key, step);
                }
            }
            if step % 257 == 0 {
                check_tree(&tree);
            }
            assert_eq!(
                tree.get(pid(key)).map(LinkRef::unlinking),
                model.get(&key).copied()
            );
        }
        check_tree(&tree);
        let mut keys: Vec<u64> = tree.iter().map(|link| link.other().word() >> 4).collect();
        keys.sort_unstable();
        assert_eq!(keys, model.keys().copied().collect::<Vec<_>>());
        assert_eq!(tree.drain().count(), model.len());
        assert!(tree.is_empty());
    }

    #[test]
    fn foreach_visits_both_subtrees_before_the_node() {
        let mut tree = MonLnkTree::<Link>::default();
        for key in 1..=7 {
            tree.insert(Link::create(node_type::LINK_PROC, pid(key), 0));
        }
        // Inserting 1..=7 in order gives root 2 with subtrees {1} and {4: 3, {6: 5, 7}}.
        let order: Vec<u64> = tree.iter().map(|link| link.other().word() >> 4).collect();
        assert_eq!(order, vec![1, 3, 5, 7, 6, 4, 2]);
    }

    #[test]
    fn lookup_insert_returns_the_duplicate() {
        let mut tree = MonLnkTree::<Link>::default();
        tree.insert(Link::create(node_type::LINK_PROC, pid(5), 0));
        let duplicate = tree
            .lookup_insert(Link::create(
                node_type::LINK_PROC,
                pid(5),
                node_flag::PRIO_ML,
            ))
            .unwrap_err();
        assert_eq!(duplicate.view().flags() & node_flag::IN_TABLE, 0);
        assert_eq!(tree.get(pid(5)).unwrap().flags() & node_flag::PRIO_ML, 0);
    }

    /// erts_monitor_dist_insert / erts_monitor_dist_delete / con_monitor_link_seq_cleanup:
    /// origin halves by pid go into the connection list, origin halves by name into the
    /// name tree; a target half takes its origin out through the shared data, a dead
    /// connection keeps nothing.
    #[test]
    fn monitor_origin_halves_enter_and_leave_the_connection() {
        let mld = MonLnkDist::with_connection(42, 7);
        let mut targets = Vec::new();
        for (reference, flags) in [
            (1_u64, 0),
            (2, node_flag::NAME),
            (3, 0),
            (4, node_flag::NAME),
        ] {
            let (origin, target) = TestMonitor::create(
                node_type::MONITOR_DIST_PROC,
                MonitorReference::ordinary(reference),
                Term::NIL,
                pid(11),
                flags,
                0,
                0,
            );
            assert!(mld.monitor_insert(origin).is_ok());
            targets.push(target);
        }
        // DOP_DEMONITOR_P by name: looked up in the name tree only.
        assert!(mld.name_monitor_remove::<u32, u32, ()>(1).is_none());
        let named = mld.name_monitor_remove::<u32, u32, ()>(2).expect("named");
        assert_eq!(named.view().other(), pid(11));
        assert!(mld.monitor_delete_other(&targets[1]).is_none());
        TestMonitor::release_both(named, targets.remove(1));
        // Demonitor through the target half: removed once.
        let origin = mld.monitor_delete_other(&targets[0]).expect("in the list");
        assert!(mld.monitor_delete_other(&targets[0]).is_none());
        TestMonitor::release_both(origin, targets.remove(0));
        // Connection down: the list (reference 3), then the name tree (reference 4).
        let taken = mld.take_monitors::<u32, u32, ()>();
        let references = taken
            .iter()
            .map(|half| half.view().reference())
            .collect::<Vec<_>>();
        assert_eq!(references, [3, 4]);
        assert!(!mld.is_alive());
        assert!(mld.monitor_delete_other(&targets[0]).is_none());
        let (origin, _target) = TestMonitor::create(
            node_type::MONITOR_DIST_PROC,
            MonitorReference::ordinary(5),
            Term::NIL,
            pid(11),
            0,
            0,
            0,
        );
        assert!(mld.monitor_insert(origin).is_err());
        drop(taken);
    }

    #[test]
    fn monitor_halves_share_one_allocation_and_free_with_the_last() {
        let (origin, target) = TestMonitor::create(
            node_type::MONITOR_PROC,
            MonitorReference::ordinary(77),
            pid(1),
            pid(2),
            node_flag::TAG,
            9,
            3,
        );
        assert!(origin.is_other_half_of(&target));
        assert_eq!(origin.view().other(), pid(2));
        assert_eq!(target.view().other(), pid(1));
        assert!(target.view().is_target());
        assert_eq!(*target.view().info(), 9);
        assert_eq!(origin.view().origin_state(), Some(&3));
        assert_eq!(target.view().origin_state(), None);
        assert_eq!(origin.view().reference(), 77);
        drop(origin);
        assert_eq!(*target.view().info(), 9);
        drop(target);
    }

    #[test]
    fn monitor_tree_and_list_hold_the_two_halves() {
        let mut origins = MonLnkTree::<TestMonitor>::default();
        let mut targets = MonitorList::<u32, u32>::default();
        let mut sent = Vec::new();
        for reference in 0..64u64 {
            let (origin, target) = TestMonitor::create(
                node_type::MONITOR_PROC,
                MonitorReference::ordinary(arinsal_sched::unique::ordinary_ref_key([
                    reference as u32,
                    1,
                    0,
                ])),
                pid(1),
                pid(2),
                0,
                reference as u32,
                0,
            );
            origins.insert(origin);
            targets.insert(target);
            sent.push(arinsal_sched::unique::ordinary_ref_key([
                reference as u32,
                1,
                0,
            ]));
        }
        check_tree(&origins);
        assert_eq!(targets.iter().count(), 64);
        for (index, reference) in sent.iter().enumerate() {
            let mut origin = origins.remove(*reference).expect("origin half");
            *origin.view_mut().origin_state().unwrap() += 1;
            let target = targets.remove_target_of(&origin).expect("target half");
            assert!(target.is_other_half_of(&origin));
            assert_eq!(*target.view().info(), index as u32);
            assert!(targets.remove_target_of(&origin).is_none());
            if index % 2 == 0 {
                drop(origin);
                drop(target);
            } else {
                drop(target);
                drop(origin);
            }
        }
        assert!(origins.is_empty());
        assert!(targets.is_empty());
    }

    #[test]
    fn a_half_in_transit_becomes_a_handle_once() {
        let (origin, target) = Monitor::<u32, u32, Half>::create(
            node_type::MONITOR_PROC,
            MonitorReference::ordinary(5),
            pid(1),
            pid(2),
            0,
            7,
            0,
        );
        let from = Term::from(arinsal_sched::Pid::new(1, 0));
        let signal = MonitorData::half_signal(target, from);
        let target = MonitorData::take_signal_half(signal).expect("target half");
        assert!(target.is_other_half_of(&origin));
        let signal = MonitorData::half_signal(origin, from);
        let origin = MonitorData::take_signal_half(signal).expect("origin half");
        similar_asserts::assert_eq!(origin.view().reference(), 5);
        drop(target);
        similar_asserts::assert_eq!(*origin.view().info(), 7);
    }

    #[test]
    fn a_target_is_removed_from_its_process_list() {
        let mut first = MonitorList::<u32, u32>::default();
        let second = MonitorList::<u32, u32>::default();
        let (origin, target) = TestMonitor::create(
            node_type::MONITOR_PROC,
            MonitorReference::ordinary(1),
            pid(1),
            pid(2),
            0,
            0,
            0,
        );
        first.insert(target);
        assert!(first.remove_target_of(&origin).is_some());
        assert!(second.is_empty());
        drop(origin);
    }

    #[test]
    fn reference_order_is_memcmp_of_the_reference_words() {
        let low = arinsal_sched::unique::ordinary_ref_key([0x0100, 0, 0]);
        let high = arinsal_sched::unique::ordinary_ref_key([0x0001, 0, 0]);
        // Little-endian memcmp: the low byte of the first word decides first.
        assert_eq!(
            ReferenceOrder::compare(ReferenceKey::from_id(low), ReferenceKey::from_id(high)),
            Ordering::Less
        );
    }
}
