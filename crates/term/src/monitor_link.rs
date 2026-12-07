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

use arinsal_erts_process::unique;
use arinsal_term::Term;
use arinsal_term::message::{OwnedSignal, sigtag};
use std::cell::UnsafeCell;
use std::cmp::Ordering;
use std::marker::PhantomData;
use std::mem::{ManuallyDrop, offset_of};
use std::ptr::NonNull;
use std::sync::atomic::{AtomicU32, Ordering as AtomicOrdering};

pub mod raw;
pub use raw::queued_monitor_origin;

type NodePtr = NonNull<MonLnkNode>;

/// Monitor and link node types (`ERTS_MON_TYPE_*`, `ERTS_LNK_TYPE_*`).
#[allow(dead_code)]
pub mod node_type {
    pub const MONITOR_PROC: u32 = 0;
    pub const MONITOR_PORT: u32 = 1;
    pub const MONITOR_TIME_OFFSET: u32 = 2;
    pub const MONITOR_DIST_PROC: u32 = 3;
    pub const MONITOR_DIST_PORT: u32 = 4;
    pub const MONITOR_RESOURCE: u32 = 5;
    pub const MONITOR_NODE: u32 = 6;
    pub const MONITOR_NODES: u32 = 7;
    pub const MONITOR_SUSPEND: u32 = 8;
    pub const MONITOR_ALIAS: u32 = 9;
    pub const LINK_PROC: u32 = MONITOR_ALIAS + 1;
    pub const LINK_PORT: u32 = MONITOR_ALIAS + 2;
    pub const LINK_DIST_PROC: u32 = MONITOR_ALIAS + 3;
    pub const LINK_DIST_PORT: u32 = MONITOR_ALIAS + 4;
}

/// Node flags (`ERTS_ML_*` in erl_monitor_link.h).
#[allow(dead_code)]
pub mod node_flag {
    const TYPE_BITS: u32 = 5;
    pub const TYPE_MASK: u32 = (1 << TYPE_BITS) - 1;
    const STATE_ALIAS_BITS: u32 = 2;
    const STATE_ALIAS_SHIFT: u32 = TYPE_BITS;
    pub const STATE_ALIAS_MASK: u32 = ((1 << STATE_ALIAS_BITS) - 1) << STATE_ALIAS_SHIFT;
    pub const STATE_ALIAS_NONE: u32 = 0;
    pub const STATE_ALIAS_UNALIAS: u32 = 1 << STATE_ALIAS_SHIFT;
    pub const STATE_ALIAS_DEMONITOR: u32 = 2 << STATE_ALIAS_SHIFT;
    pub const STATE_ALIAS_ONCE: u32 = 3 << STATE_ALIAS_SHIFT;
    const BASE: u32 = TYPE_BITS + STATE_ALIAS_BITS;
    pub const TARGET: u32 = 1 << BASE;
    pub const IN_TABLE: u32 = 1 << (BASE + 1);
    pub const IN_SUBTABLE: u32 = 1 << (BASE + 2);
    pub const NAME: u32 = 1 << (BASE + 3);
    pub const EXTENDED: u32 = 1 << (BASE + 4);
    pub const SPAWN_PENDING: u32 = 1 << (BASE + 5);
    pub const SPAWN_MONITOR: u32 = 1 << (BASE + 6);
    pub const SPAWN_LINK: u32 = 1 << (BASE + 7);
    pub const SPAWN_ABANDONED: u32 = 1 << (BASE + 8);
    pub const SPAWN_NO_SMSG: u32 = 1 << (BASE + 9);
    pub const SPAWN_NO_EMSG: u32 = 1 << (BASE + 10);
    pub const TAG: u32 = 1 << (BASE + 11);
    pub const PRIO_ML: u32 = 1 << (BASE + 12);
    pub const PRIO_ALIAS: u32 = 1 << (BASE + 13);
    pub const SPAWN_LINK_PRIO: u32 = 1 << (BASE + 14);
    /// The monitor key is a PID reference; its creator is the other pid in `MonitorData`.
    pub const PID_REF: u32 = 1 << (BASE + 15);
    /// `ERTS_ML_FLGS_SPAWN` (erl_monitor_link.h): the flags of a pending distributed spawn.
    pub const SPAWNS: u32 = SPAWN_PENDING
        | SPAWN_MONITOR
        | SPAWN_LINK
        | SPAWN_ABANDONED
        | SPAWN_NO_SMSG
        | SPAWN_NO_EMSG
        | SPAWN_LINK_PRIO;
    /// Flags a holder may not change: the container state and the half's identity.
    pub const RESERVED: u32 = TYPE_MASK | TARGET | IN_TABLE;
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

/// The container links of a node: a node is in at most one tree or list at a time, or queued
/// as a signal, when the signal header overlays them (`ErtsMonLnkNode.node.signal`).
#[repr(C)]
union NodeLinks {
    _signal: std::mem::MaybeUninit<
        [usize; arinsal_term::message::NODE_HEADER_BYTES / std::mem::size_of::<usize>()],
    >,
    tree: TreeLinks,
    list: ListLinks,
}

/// One monitor half or link (`ErtsMonLnkNode`).
#[repr(C)]
pub struct MonLnkNode {
    node: NodeLinks,
    /// `other.item`: the far end as an `Eterm` word (internal pid or port, boxed external pid,
    /// node name atom, ...), or the immediate reason of a queued monitor-down signal.
    other: MonitorOther,
    /// Offset from the start of the containing structure to this node.
    offset: u16,
    /// Offset from this node to its key.
    key_offset: u16,
    flags: u32,
}

#[repr(C)]
union MonitorOther {
    item: Term,
    ptr: NonNull<()>,
}

impl MonLnkNode {
    // Port of erts/emulator/beam/erl_monitor_link.c (erts_monitor_create,
    // erts_link_internal_create, erts_link_external_create), OTP-29.1.1.
    fn new(other: MonitorOther, offset: usize, key_offset: usize, flags: u32) -> Self {
        Self {
            // The queue, tree or list initializes its own overlay when it takes the node.
            node: NodeLinks {
                _signal: std::mem::MaybeUninit::uninit(),
            },
            other,
            offset: u16::try_from(offset).expect("node offset fits"),
            key_offset: u16::try_from(key_offset).expect("key offset fits"),
            flags,
        }
    }
}

/// Order of keys in a tree (erts `ml_cmp_keys` for the key kinds this tree holds).
pub trait KeyOrder {
    fn compare(left: Term, right: Term) -> Ordering;
}

/// The ordinary or pid reference thing copied into `ErtsMonitorDataHeap.ref_heap`
/// (`ErtsORefThing` / `ErtsPRefThing`): a pid reference carries its creator in `num[3..5]`.
// Port of erts/emulator/beam/erl_term.h (ERTS_REF_THING_HEADER, ERTS_PID_REF_THING_HEADER,
// ERTS_ORDINARY_REF_MARKER, write_pid_ref_thing), OTP-29.1.1.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct InlineReference {
    header: u64,
    marker: u32,
    numbers: [u32; 3],
    /// `num[3]`, `num[4]` of a pid reference: the low and high halves of the creator pid.
    pid: [u32; 2],
}

/// References compare as erts compares internal references: `ml_cmp_keys` uses `sys_memcmp` on
/// the ordinary reference number words (`internal_non_magic_ref_thing_numbers`).
pub struct ReferenceOrder;

impl KeyOrder for ReferenceOrder {
    /// Port of erts/emulator/beam/erl_monitor_link.c (`ml_cmp_keys`), OTP-29.1.1: compare the
    /// inline reference-number bytes in the same order as `sys_memcmp`.
    #[inline(always)]
    fn compare(left: Term, right: Term) -> Ordering {
        match (left.is_immed(), right.is_immed()) {
            (true, true) => PidOrder::compare(left, right),
            (true, false) => Ordering::Less,
            (false, true) => Ordering::Greater,
            (false, false) => raw::compare_ref_keys(left, right),
        }
    }
}

/// Link keys: the `Eterm` word at the far end (internal pid, internal port, boxed external
/// pid), ordered as `ml_cmp_keys` orders them.
pub struct PidOrder;

impl KeyOrder for PidOrder {
    /// Port of erts/emulator/beam/erl_monitor_link.c:91 (ml_cmp_keys), OTP-29.1.1: equal words
    /// are equal; two immediates compare by `_TAG_IMMED1_MASK` tag (pid < port), then by
    /// word; an immediate sorts before a boxed key; two boxed keys compare by contents.
    #[inline(always)]
    fn compare(left: Term, right: Term) -> Ordering {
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
pub trait NodeHandle: Sized + sealed::NodeHandle {
    /// Key order of the trees holding this kind of node.
    type Order: KeyOrder;
    /// Give up ownership of the node to a container.
    fn into_node(self) -> NodePtr;
    /// Take ownership of a node a container held, which came from `into_node` of this type.
    fn from_node(node: ContainedNode<Self>) -> Self;
}

/// A node taken out of a container, to be turned back into its handle type.
pub struct ContainedNode<H> {
    node: NodePtr,
    _handle: PhantomData<H>,
}

mod sealed {
    pub trait NodeHandle {}

    impl<I: super::MonitorDataPart, O: super::MonitorDataPart, S> NodeHandle
        for super::Monitor<I, O, S>
    {
    }
    impl NodeHandle for super::Link {}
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

/// `ml->flags = flags` as one 32-bit store, the width gcc gives every erts
/// `ml->flags |= / &= ERTS_ML_FLG_*` (`orl $0x100,0x2c(..)` in erts_monitor_tree_insert). LLVM
/// otherwise narrows the read-modify-write to the one byte that changes (`orb $0x1,0x2d(..)`),
/// and the next 32-bit `flags` read of the same node (insert then demonitor in one signal batch)
/// cannot forward from it and stalls until the byte store retires.
// Port of erts/emulator/beam/erl_monitor_link.h:668,692 (erts_ml_dl_list_insert__,
// erts_ml_dl_list_delete__: `ml->flags |= / &= ~ERTS_ML_FLG_IN_TABLE`), OTP-29.1.1.
fn set_node_flags(node: NodePtr, flags: u32) {
    // SAFETY: as in `node_flags`; the caller holds exclusive access to the node.
    unsafe { (&raw mut (*node.as_ptr()).flags).write_volatile(flags) }
}

fn node_other(node: NodePtr) -> Term {
    raw::other_item(node)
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

/// A red-black tree of monitor or link nodes (`ERTS_P_MONITORS`, `ERTS_P_LINKS`): the one
/// root pointer erts keeps in the process struct.
#[repr(transparent)]
pub struct MonLnkTree<H: NodeHandle> {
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
    pub fn is_empty(&self) -> bool {
        self.root.is_none()
    }

    /// `mon_lnk_rbt_lookup`.
    // Port of erts/emulator/beam/erl_rbtree.h:1252 (`mon_lnk_rbt_lookup`), OTP-29.1.1.
    #[inline]
    fn lookup_node(&self, key: Term) -> Option<NodePtr> {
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
    fn lookup_create_node(&mut self, key: Term, create: impl FnOnce() -> H) -> (NodePtr, bool) {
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
        let key = node_key(n);
        raw::init_tree_links(n);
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
    pub fn drain(&mut self) -> TreeDrain<H> {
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
pub struct TreeDrain<H: NodeHandle> {
    next: Option<NodePtr>,
    _handles: PhantomData<H>,
}

impl<H: NodeHandle> TreeDrain<H> {
    /// Whether every node was handed out: the walk has no node left (`*root == NULL` of
    /// mon_lnk_rbt_foreach_destroy_yielding).
    pub fn is_done(&self) -> bool {
        self.next.is_none()
    }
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

/// A doubly linked circular list of monitor target halves (`ERTS_P_LT_MONITORS`): the one
/// list pointer erts keeps in the process struct.
#[repr(transparent)]
pub struct MonitorList<I: MonitorDataPart, O: MonitorDataPart, S = ()> {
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
    /// An empty monitor list (`NULL`).
    pub const fn new() -> Self {
        Self {
            first: None,
            _handles: PhantomData,
        }
    }

    #[cfg(test)]
    pub fn is_empty(&self) -> bool {
        self.first.is_none()
    }

    /// `erts_ml_dl_list_insert__`: append before the first node.
    // Port of erts/emulator/beam/erl_monitor_link.h:1444 (`ERTS_GLB_INLINE erts_monitor_list_insert`),
    // OTP-29.1.1.
    #[inline]
    pub fn insert(&mut self, monitor: Monitor<I, O, S>) {
        debug_assert!(monitor.view().is_target());
        let ml = monitor.into_node();
        debug_assert_eq!(node_flags(ml) & node_flag::IN_TABLE, 0);
        match self.first {
            None => {
                raw::init_list_links(ml, ml, ml);
                self.first = Some(ml);
            }
            Some(first) => {
                let last = list_links(first).prev.expect("circular list");
                raw::init_list_links(ml, first, last);
                list_links_mut(first).prev = Some(ml);
                list_links_mut(last).next = Some(ml);
            }
        }
        set_node_flags(ml, node_flags(ml) | node_flag::IN_TABLE);
    }

    /// `erts_ml_dl_list_delete__`.
    // Port of erts/emulator/beam/erl_monitor_link.h:1450 (`ERTS_GLB_INLINE erts_monitor_list_delete`),
    // OTP-29.1.1.
    #[inline]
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
    #[inline]
    pub fn remove_target_of(&mut self, origin: &Monitor<I, O, S>) -> Option<Monitor<I, O, S>> {
        let target = origin.target_node();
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
    pub fn iter(&self) -> impl Iterator<Item = MonitorRef<'_, I, O, S>> {
        self.nodes().into_iter().map(|node| MonitorRef {
            node,
            _monitor: PhantomData,
        })
    }

    /// `erts_monitor_list_foreach_delete`: empty the list in list order.
    // Port of erts/emulator/beam/erl_monitor_link.c (erts_monitor_list_foreach_delete),
    // OTP-29.1.1: the list is detached and walked in place, the next node read before the
    // current one is handed out.
    pub fn drain(&mut self) -> ListDrain<I, O, S> {
        ListDrain {
            next: self.first.take(),
            first: None,
            _handles: PhantomData,
        }
    }
}

/// The halves of a detached monitor list in list order ([`MonitorList::drain`]). Halves not
/// taken when it is dropped are released.
pub struct ListDrain<I: MonitorDataPart, O: MonitorDataPart, S = ()> {
    next: Option<NodePtr>,
    /// The first node handed out; the walk ends when the circle comes back to it.
    first: Option<NodePtr>,
    _handles: PhantomData<Monitor<I, O, S>>,
}

impl<I: MonitorDataPart, O: MonitorDataPart, S> ListDrain<I, O, S> {
    /// Whether every half was handed out (`ml == first` of
    /// ml_dl_list_foreach_delete_yielding).
    pub fn is_done(&self) -> bool {
        self.next.is_none()
    }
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

/// The common prefix of the monitor allocation, `ErtsMonitorData`.
// Port of erts/emulator/beam/erl_monitor_link.h (ErtsMonitorData), OTP-29.1.1.
#[repr(C)]
pub struct MonitorData<I: MonitorDataPart, O: MonitorDataPart, S = ()> {
    origin: UnsafeCell<MonLnkNode>,
    u: MonitorTarget,
    reference: Term,
    reference_count: AtomicU32,
    _types: PhantomData<MonitorTypes<I, O, S>>,
}

type MonitorTypes<I, O, S> = fn() -> (I, O, S);

#[repr(C)]
union MonitorTarget {
    target: ManuallyDrop<UnsafeCell<MonLnkNode>>,
    ref_heap: InlineReference,
}

// Port of erts/emulator/beam/erl_monitor_link.h (ErtsMonitorDataHeap), OTP-29.1.1.
#[repr(C)]
pub struct MonitorDataHeap<I: MonitorDataPart, O: MonitorDataPart, S> {
    md: MonitorData<I, O, S>,
    ref_heap: InlineReference,
}

// Port of erts/emulator/beam/erl_monitor_link.h (ErtsMonitorDataTagHeap), OTP-29.1.1.
#[repr(C)]
pub struct MonitorDataTagged<I: MonitorDataPart, O: MonitorDataPart, S> {
    md: MonitorData<I, O, S>,
    tag: arinsal_term::message::HeapFragmentTerm,
    ref_heap: InlineReference,
}

// Port of erts/emulator/beam/erl_monitor_link.h (ErtsMonitorDataExtended), OTP-29.1.1.
#[repr(C)]
pub struct MonitorDataExtended<I: MonitorDataPart, O: MonitorDataPart, S> {
    md: MonitorData<I, O, S>,
    u: MonitorExtendedData,
    uptr: UnsafeCell<MonitorExtendedPointer>,
    dist: Option<std::sync::Arc<MonLnkDist>>,
    heap: [std::mem::MaybeUninit<u64>; 0],
}

#[repr(C)]
union MonitorExtendedPointer {
    off_heap: usize,
    node_monitors: Option<NodePtr>,
}

#[repr(C)]
union MonitorExtendedData {
    name: ManuallyDrop<arinsal_term::message::HeapFragmentTerm>,
    refc: ManuallyDrop<std::cell::Cell<usize>>,
}

// Port of erts/emulator/beam/erl_monitor_link.h (ErtsMonitorSuspend), OTP-29.1.1.
#[repr(C)]
pub struct MonitorSuspend<I: MonitorDataPart, O: MonitorDataPart, S> {
    md: MonitorData<I, O, S>,
    next: UnsafeCell<Option<NonNull<Self>>>,
    state: std::sync::atomic::AtomicUsize,
}

/// One half of a monitor a process holds: an origin entry in `ERTS_P_MONITORS` or a target
/// entry in `ERTS_P_LT_MONITORS` (or, for a remote origin, in `ERTS_P_MONITORS`).
pub type ProcessMonitor = Monitor<MonitorInfo, OriginMonitor>;
/// `ERTS_P_LINKS`: the links of a process, keyed by the pid at the other end.
pub type LinkTree = MonLnkTree<Link>;
/// `ERTS_P_MONITORS`: origin halves, and target halves of remote origins, keyed by reference.
pub type MonitorTree = MonLnkTree<ProcessMonitor>;
/// `ERTS_P_LT_MONITORS`: target halves of local monitors.
pub type TargetMonitorList = MonitorList<MonitorInfo, OriginMonitor>;

pub type ProcessSuspendMonitor = MonitorSuspend<MonitorInfo, OriginMonitor, ()>;

const _: () = {
    type I = MonitorInfo;
    type O = OriginMonitor;
    assert!(std::mem::size_of::<MonitorData<I, O>>() == 112);
    assert!(std::mem::size_of::<MonitorDataHeap<I, O, ()>>() == arinsal_alloc::typed::MONITOR_SIZE);
    assert!(std::mem::size_of::<MonitorDataTagged<I, O, ()>>() == 152);
    assert!(std::mem::offset_of!(MonitorDataExtended<I, O, ()>, heap) == 136);
    assert!(std::mem::size_of::<MonitorSuspend<I, O, ()>>() == 128);
};

/// Types used by owners of an ERTS monitor half.
pub trait MonitorDataPart {}

impl<T: Copy> MonitorDataPart for T {}
/// The shared-data type of process monitors (`ErtsMonitorData` as processes, ports and
/// connections hold it); `erts_monitor_create` takes its fields as arguments.
#[derive(Debug, Default)]
pub struct MonitorInfo;

impl crate::monitor_link::MonitorDataPart for MonitorInfo {}

/// The external watcher of an `ERTS_MON_TYPE_DIST_PROC` monitor of a local process, as
/// `ErtsMonitorDataExtended` keeps it: the watcher pid (`md.u.target.other.item`), the
/// reference as the remote node made it (`md.ref`, copied into the monitor's `heap`), and the
/// connection the origin half was inserted in (`dist`).
#[derive(Debug)]
pub struct DistOrigin {
    pub watcher: Term,
    pub reference: Term,
    pub dist: std::sync::Arc<crate::monitor_link::MonLnkDist>,
}

impl DistOrigin {
    /// Copy both external terms into the monitor's heap (erts_monitor_create).
    pub fn new(
        watcher: Term,
        reference: Term,
        dist: std::sync::Arc<crate::monitor_link::MonLnkDist>,
    ) -> Self {
        Self {
            watcher,
            reference,
            dist,
        }
    }

    /// `md.ref`.
    pub fn reference(&self) -> Term {
        self.reference
    }
}

/// Alias lifecycle stored in the origin monitor entry.
// Port of erts/emulator/beam/erl_monitor_link.h (ERTS_ML_STATE_ALIAS_*), OTP-29.1.1.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AliasMode {
    ExplicitUnalias,
    Demonitor,
    ReplyDemonitor,
}

/// An origin-side entry in the per-process monitor tree.
// Port of erts/emulator/beam/erl_monitor_link.c (monitor tree origin entries), OTP-29.1.1.
#[derive(Clone, Debug)]
pub enum OriginMonitor {
    Process(OriginHalf),
    Distributed,
    /// `ERTS_MON_TYPE_PORT`: the port id (none when `name` is not registered) and the
    /// registered name the monitor was created with.
    Port {
        port_id: Option<Term>,
        name: Option<arinsal_term::Atom>,
    },
    /// `ERTS_MON_TYPE_DIST_PORT`: an external port of an old incarnation of this node.
    DistPort {
        object: Term,
    },
    Alias,
    Suspend,
    /// `ERTS_MON_TYPE_RESOURCE`: its origin belongs to the resource monitor tree.
    Resource,
    /// `ERTS_MON_TYPE_NODE`, keyed by the node name.
    Node,
    /// `ERTS_MON_TYPE_NODES`, keyed by the node monitor options word.
    Nodes,
    /// `ERTS_MON_TYPE_TIME_OFFSET`: monitors `clock_service` for time offset changes.
    TimeOffset,
    /// `ERTS_MON_TYPE_PORT` with a port as the origin (`driver_monitor_process`): the process
    /// holds the target half.
    PortOrigin,
}

impl crate::monitor_link::MonitorDataPart for OriginMonitor {}

impl OriginMonitor {
    /// The erts monitor type of this entry (`ERTS_MON_TYPE_*`).
    pub fn kind(&self) -> u32 {
        use crate::monitor_link::node_type;
        match self {
            Self::Process(_) => node_type::MONITOR_PROC,
            Self::Distributed => node_type::MONITOR_DIST_PROC,
            Self::Port { .. } | Self::PortOrigin => node_type::MONITOR_PORT,
            Self::DistPort { .. } => node_type::MONITOR_DIST_PORT,
            Self::Alias => node_type::MONITOR_ALIAS,
            Self::Suspend => node_type::MONITOR_SUSPEND,
            Self::Resource => node_type::MONITOR_RESOURCE,
            Self::Node => node_type::MONITOR_NODE,
            Self::Nodes => node_type::MONITOR_NODES,
            Self::TimeOffset => node_type::MONITOR_TIME_OFFSET,
        }
    }
}

/// Origin state of a local process monitor; the target is the half's `other` and the shared
/// data is its [`MonitorInfo`].
#[derive(Clone, Debug)]
pub struct OriginHalf;

/// A signal value that a monitor half in transit stands for. The target half is the monitor
/// signal, the origin half the demonitor signal; both are made when the receiver takes them
/// out of its queue (erl_proc_sig_queue.c, handle_incoming reads the `ErtsMonitor` itself).
pub trait HalfSignal<I: MonitorDataPart, O: MonitorDataPart, S = ()>:
    arinsal_term::message::SignalHost + Sized
{
    /// The signal of `data`'s `target` or origin half, which owns the in-flight reference.
    fn from_half(half: Monitor<I, O, S>, down: bool) -> Self;

    /// Value made when a link allocation's signal header is taken for disposal.
    fn from_link_signal(header: NonNull<u8>) -> Self;

    /// Value made when a queued unlink operation is materialised for disposal.
    fn from_unlink_signal(from: Term, id: u64, ack: bool) -> Self;
}

/// `ErtsSigUnlinkOp`: the node header, the endpoint sending this operation, and its id.
// Port of erts/emulator/beam/erl_proc_sig_queue.h (ErtsNonMsgSignal, ErtsSigUnlinkOp), OTP-29.1.1.
#[repr(C)]
struct UnlinkOpData {
    header: [usize; arinsal_term::message::NODE_HEADER_BYTES / std::mem::size_of::<usize>()],
    from: Term,
    id: u64,
}

/// Unique owner of a `SIG_DATA` unlink operation while it is outside a signal queue: the
/// `ErtsSigUnlinkOp *` itself, freed with `erts_free(ERTS_ALC_T_SIG_DATA, sulnk)`.
pub struct UnlinkOp {
    op: NonNull<UnlinkOpData>,
}

const UNLINK_OP_WORDS: usize =
    std::mem::size_of::<UnlinkOpData>().div_ceil(std::mem::size_of::<u64>());
const _: () = assert!(std::mem::size_of::<UnlinkOpData>() == 6 * std::mem::size_of::<u64>());

impl UnlinkOp {
    /// Allocate the unlink operation before sending it to the other link endpoint.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c
    // (erts_proc_sig_make_unlink_op), OTP-29.1.1.
    pub fn new(from: Term, id: u64) -> Self {
        Self {
            op: raw::make_unlink_op(from, id),
        }
    }

    /// Take an unlink operation from its popped queue node and its decoded tag.
    pub fn take_signal<S: arinsal_term::message::SignalHost>(
        signal: OwnedSignal<S>,
        tag: usize,
    ) -> Option<(Self, Term, u64, bool)> {
        let ack = match sigtag::op(tag) {
            sigtag::OP_UNLINK if sigtag::is_host(tag) => false,
            sigtag::OP_UNLINK_ACK if sigtag::is_host(tag) => true,
            _ => return None,
        };
        let op = Self {
            op: signal.into_raw().cast(),
        };
        let (from, id) = op.fields();
        Some((op, from, id, ack))
    }

    /// Forward the same operation allocation as the unlink acknowledgement.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c (erts_proc_sig_send_unlink_ack), OTP-29.1.1.
    pub fn into_ack_signal<I: MonitorDataPart, O: MonitorDataPart, S>(
        mut self,
        from: Term,
    ) -> OwnedSignal<S>
    where
        S: HalfSignal<I, O>,
    {
        self.set_from(from);
        self.into_signal::<I, O, S>(true)
    }

    /// Queue the same allocation as the unlink request or acknowledgment.
    pub fn into_signal<I: MonitorDataPart, O: MonitorDataPart, S>(self, ack: bool) -> OwnedSignal<S>
    where
        S: HalfSignal<I, O>,
    {
        let (from, _) = self.fields();
        let header = self.op.cast::<u8>();
        std::mem::forget(self);
        let op = if ack {
            sigtag::OP_UNLINK_ACK
        } else {
            sigtag::OP_UNLINK
        };
        let ty = if from.is_port() {
            sigtag::TYPE_LNK_PORT
        } else {
            sigtag::TYPE_LNK_PROC
        };
        OwnedSignal::host_node(header, sigtag::make_tag(op, ty, 0))
    }

    /// The signal of a queued unlink operation of `tag` sent by `from`, made when it is taken
    /// out for disposal; the operation is freed.
    ///
    /// # Safety
    ///
    /// `header` must point to the live allocation passed to [`Self::into_signal`] and must be taken
    /// only once after its queue ownership ends.
    pub unsafe fn take_host<I: MonitorDataPart, O: MonitorDataPart, S>(
        tag: usize,
        header: NonNull<u8>,
    ) -> S
    where
        S: HalfSignal<I, O>,
    {
        let op = Self { op: header.cast() };
        let (from, id) = op.fields();
        drop(op);
        S::from_unlink_signal(from, id, sigtag::op(tag) == sigtag::OP_UNLINK_ACK)
    }

    /// Sending endpoint and id of the unlink operation.
    pub fn fields(&self) -> (Term, u64) {
        raw::unlink_fields(self.op)
    }

    /// Set the sending endpoint when forwarding the operation as an acknowledgment.
    pub fn set_from(&mut self, from: Term) {
        raw::set_unlink_from(self.op, from);
    }
}

impl Drop for UnlinkOp {
    /// `erts_proc_sig_destroy_unlink_op(sulnk)`.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c (erts_proc_sig_destroy_unlink_op),
    // OTP-29.1.1.
    fn drop(&mut self) {
        arinsal_alloc::typed::erts_free(
            arinsal_alloc::typed::ErtsAlcType::SIG_DATA,
            self.op.cast(),
        );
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
    fn from_node<'a>(node: NodePtr) -> &'a Self {
        raw::monitor_data(node)
    }

    /// Queue the monitor half itself as its signal node, as `erts_proc_sig_send_monitor` and
    /// `erts_proc_sig_send_demonitor` do: `ERTS_SIG_Q_OP_MONITOR` for a target half,
    /// `ERTS_SIG_Q_OP_DEMONITOR` for an origin half.
    #[inline]
    pub fn half_signal<H>(this: Monitor<I, O, S>) -> arinsal_term::message::OwnedSignal<H>
    where
        H: HalfSignal<I, O, S>,
    {
        let op = if this.view().is_target() {
            sigtag::OP_MONITOR
        } else {
            sigtag::OP_DEMONITOR
        };
        Self::half_signal_with_tag(this, op, None)
    }

    /// Queue a monitor target half directly as `ERTS_SIG_Q_OP_MONITOR` (`erts_proc_sig_send_monitor`).
    // Port of erts/emulator/beam/erl_proc_sig_queue.c:2954 (erts_proc_sig_send_monitor), OTP-29.1.1.
    #[inline]
    pub fn target_monitor_signal<H>(this: Monitor<I, O, S>) -> arinsal_term::message::OwnedSignal<H>
    where
        H: HalfSignal<I, O, S>,
    {
        debug_assert!(this.view().is_target());
        Self::half_signal_with_tag(this, sigtag::OP_MONITOR, None)
    }

    /// Queue a monitor origin half directly as `ERTS_SIG_Q_OP_DEMONITOR` (`erts_proc_sig_send_demonitor`).
    // Port of erts/emulator/beam/erl_proc_sig_queue.c:2930 (erts_proc_sig_send_demonitor), OTP-29.1.1.
    #[inline]
    pub fn origin_demonitor_signal<H>(
        this: Monitor<I, O, S>,
    ) -> arinsal_term::message::OwnedSignal<H>
    where
        H: HalfSignal<I, O, S>,
    {
        debug_assert!(!this.view().is_target());
        Self::half_signal_with_tag(this, sigtag::OP_DEMONITOR, None)
    }

    /// Queue the target half as an immediate monitor-down signal.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c (erts_proc_sig_send_monitor_down), OTP-29.1.1.
    #[inline]
    pub fn half_down_signal<H>(
        this: Monitor<I, O, S>,
        reason: Term,
    ) -> arinsal_term::message::OwnedSignal<H>
    where
        H: HalfSignal<I, O, S>,
    {
        debug_assert!(this.view().is_target());
        debug_assert!(!reason.is_pointer());
        Self::half_signal_with_tag(this, sigtag::OP_MONITOR_DOWN, Some(reason))
    }

    /// The handle is the only owner of its half (erts: the `ErtsMonitor` is either in a tree,
    /// in a signal queue or being handled), so queueing it needs no state change on the data:
    /// its reference moves into the signal node.
    #[inline]
    fn half_signal_with_tag<H>(
        this: Monitor<I, O, S>,
        op: u32,
        down_reason: Option<Term>,
    ) -> arinsal_term::message::OwnedSignal<H>
    where
        H: HalfSignal<I, O, S>,
    {
        if let Some(reason) = down_reason {
            raw::set_other(this.node, reason);
        }
        let kind = this.view().kind();
        let node = this.into_node();
        let header = node.cast::<u8>();
        arinsal_term::message::OwnedSignal::host_node(header, sigtag::make_tag(op, kind, 0))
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
    pub unsafe fn take_host<H>(tag: usize, header: NonNull<u8>) -> H
    where
        H: HalfSignal<I, O, S>,
    {
        let node = header.cast::<MonLnkNode>();
        let op = sigtag::op(tag);
        if op == sigtag::OP_LINK {
            return H::from_link_signal(header);
        }
        H::from_half(
            Monitor::from_node(ContainedNode {
                node,
                _handle: PhantomData,
            }),
            op == sigtag::OP_MONITOR_DOWN,
        )
    }

    /// Queue a local link allocation as its link signal.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c (erts_proc_sig_send_link), OTP-29.1.1.
    pub fn link_signal<H>(link: Link) -> arinsal_term::message::OwnedSignal<H>
    where
        H: HalfSignal<I, O, S>,
    {
        arinsal_term::message::OwnedSignal::host_node(
            link.into_signal_header(),
            sigtag::make_tag(sigtag::OP_LINK, sigtag::TYPE_LNK_PROC, 0),
        )
    }

    /// Take a queued monitor or demonitor half back from its intrusive signal node.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c (erts_proc_sig_handle_incoming), OTP-29.1.1.
    #[inline]
    pub fn take_signal_half<H>(signal: arinsal_term::message::OwnedSignal<H>) -> Monitor<I, O, S>
    where
        H: HalfSignal<I, O, S>,
    {
        // Monitor insertion writes the overlay links. Demonitor releases the origin
        // without inserting it into a container.
        Monitor::from_node(ContainedNode {
            node: signal.into_raw().cast(),
            _handle: PhantomData,
        })
    }
}

/// One half of a monitor, owned by the process that holds it (`ErtsMonitor`).
pub struct Monitor<I: MonitorDataPart, O: MonitorDataPart, S = ()> {
    node: NodePtr,
    _data: PhantomData<MonitorData<I, O, S>>,
}

impl<I: MonitorDataPart, O: MonitorDataPart, S> Drop for Monitor<I, O, S> {
    // Port of erts/emulator/beam/erl_monitor_link.h:1504 (ERTS_GLB_INLINE erts_monitor_release),
    // OTP-29.1.1.
    #[inline]
    fn drop(&mut self) {
        raw::release_monitor::<I, O, S>(self.node, 1);
    }
}

/// The identity in a monitor key, including the creator stored by a PID reference.
#[derive(Clone, Copy)]
pub struct MonitorReference {
    term: Term,
    flags: u32,
}

impl MonitorReference {
    pub fn ordinary(term: Term) -> Self {
        Self { term, flags: 0 }
    }

    pub fn pid_ref(term: Term) -> Self {
        Self {
            term,
            flags: node_flag::PID_REF,
        }
    }

    pub fn is_pid_ref(self) -> bool {
        self.flags & node_flag::PID_REF != 0
    }

    // Port of erts/emulator/beam/erl_monitor_link.h (ERTS_ML_STATE_ALIAS_*), OTP-29.1.1.
    pub fn with_alias_mode(mut self, mode: AliasMode) -> Self {
        self.flags |= match mode {
            AliasMode::ExplicitUnalias => node_flag::STATE_ALIAS_UNALIAS,
            AliasMode::Demonitor => node_flag::STATE_ALIAS_DEMONITOR,
            AliasMode::ReplyDemonitor => node_flag::STATE_ALIAS_ONCE,
        };
        self
    }

    // Port of erts/emulator/beam/erl_monitor_link.h (ERTS_ML_FLG_PRIO_ALIAS), OTP-29.1.1.
    pub fn with_alias_priority(mut self) -> Self {
        self.flags |= node_flag::PRIO_ALIAS;
        self
    }

    /// `ERTS_ML_FLG_PRIO_ML` (erts_monitor_opts `priority`): the DOWN is a priority message.
    pub fn with_prio_ml(mut self) -> Self {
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
            _data: PhantomData,
        }
    }
}

impl<I: MonitorDataPart, O: MonitorDataPart, S> Monitor<I, O, S> {
    /// `erts_monitor_create(type, ref, orgn, trgt, name, tag)`: both halves of a new monitor.
    /// The origin half's `other` is `target`, the target half's `other` is `origin`. `name` is
    /// `NIL` unless the monitor is by name (or holds a pending spawn's reply tag); `tag` is
    /// `None` for `THE_NON_VALUE`.
    // Port of erts/emulator/beam/erl_monitor_link.c (erts_monitor_create), OTP-29.1.1.
    #[inline]
    pub fn create(
        kind: u32,
        reference: MonitorReference,
        origin: Term,
        target: Term,
        name: Term,
        tag: Option<Term>,
    ) -> (Self, Self) {
        assert_ne!(
            kind,
            node_type::MONITOR_RESOURCE,
            "resource monitors require a resource pointer"
        );
        Self::create_with_origin(
            kind,
            reference,
            MonitorOther { item: origin },
            target,
            name,
            tag,
        )
    }

    /// `erts_monitor_create(type, ref, orgn, trgt, name, tag)` followed by
    /// `mdp->origin.flags |= add_oflags` (bif.c:786-789).
    // Port of erts/emulator/beam/erl_monitor_link.c:856 (erts_monitor_create) and
    // bif.c:786-789, OTP-29.1.1.
    #[inline]
    pub fn create_with_oflags(
        kind: u32,
        ref_term: Term,
        add_oflags: u32,
        origin: Term,
        target: Term,
        name: Term,
        tag: Option<Term>,
    ) -> (Self, Self) {
        debug_assert_ne!(kind, node_type::MONITOR_RESOURCE);
        debug_assert_eq!(add_oflags & node_flag::RESERVED, 0);
        Self::create_with_origin(
            kind,
            MonitorReference {
                term: ref_term,
                flags: add_oflags,
            },
            MonitorOther { item: origin },
            target,
            name,
            tag,
        )
    }

    #[inline]
    fn create_with_origin(
        kind: u32,
        reference: MonitorReference,
        origin: MonitorOther,
        target: Term,
        name: Term,
        tag: Option<Term>,
    ) -> (Self, Self) {
        debug_assert!(kind < node_type::MONITOR_ALIAS);
        let (origin, target) = raw::create_monitor::<I, O, S>(
            kind,
            reference.term,
            origin,
            target,
            name,
            tag.unwrap_or(Term::NON_VALUE),
        );
        let add_oflags = reference.flags & !node_flag::PID_REF;
        if add_oflags != 0 {
            set_node_flags(origin, node_flags(origin) | add_oflags);
        }
        (
            Self {
                node: origin,
                _data: PhantomData,
            },
            Self {
                node: target.expect("a monitor pair contains its target"),
                _data: PhantomData,
            },
        )
    }

    /// `mdep->dist = dist` on a just created extended monitor (dist.c, bif.c after
    /// `erts_monitor_create`).
    pub fn set_dist(&self, dist: std::sync::Arc<MonLnkDist>) {
        debug_assert!(node_flags(self.node) & node_flag::EXTENDED != 0);
        raw::set_monitor_dist::<I, O, S>(self.node, dist);
    }

    // Port of erts/emulator/beam/erl_monitor_link.c (erts_monitor_create, ERTS_MON_TYPE_ALIAS).
    pub fn create_alias(reference: MonitorReference, creator: Term) -> Self {
        let (node, _) = raw::create_monitor::<I, O, S>(
            node_type::MONITOR_ALIAS,
            reference.term,
            MonitorOther { item: creator },
            Term::NIL,
            Term::NIL,
            Term::NON_VALUE,
        );
        let add_oflags = reference.flags & !node_flag::PID_REF;
        if add_oflags != 0 {
            set_node_flags(node, node_flags(node) | add_oflags);
        }
        Self {
            node,
            _data: PhantomData,
        }
    }

    pub fn view(&self) -> MonitorRef<'_, I, O, S> {
        MonitorRef {
            node: self.node,
            _monitor: PhantomData,
        }
    }

    /// Release a node monitor origin and the target if its connection still owns it.
    // Port of erts/emulator/beam/erl_process.c (erts_proc_exit_handle_monitor), OTP-29.1.1.
    pub fn release_node_monitor(self) {
        assert_eq!(self.view().kind(), node_type::MONITOR_NODE);
        if let Some(target) = self.view().dist().monitor_delete_other(&self) {
            Self::release_both(self, target);
        }
    }

    /// Reach the origin of a DOWN from its target half while holding the origin process MAIN.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c (erts_proc_sig_handle_incoming,
    // ERTS_SIG_Q_OP_MONITOR_DOWN), OTP-29.1.1.
    pub fn down_origin(&self) -> Option<MonitorRef<'_, I, O, S>> {
        debug_assert!(self.view().is_target());
        let node = raw::origin_node(MonitorData::<I, O, S>::from_node(self.node));
        (node_flags(node) & node_flag::IN_TABLE != 0).then_some(MonitorRef {
            node,
            _monitor: PhantomData,
        })
    }

    /// The origin pid stored in the target node, used to validate its signal sender.
    pub fn origin_id(&self) -> Term {
        raw::queued_monitor_origin(self.target_node().cast())
    }

    pub fn suspend_monitor(&self) -> NonNull<ProcessSuspendMonitor> {
        debug_assert_eq!(self.view().kind(), node_type::MONITOR_SUSPEND);
        node_to_main(self.node).cast()
    }

    pub fn in_table(&self) -> bool {
        self.view().flags() & node_flag::IN_TABLE != 0
    }

    fn target_node(&self) -> NodePtr {
        raw::target_node(MonitorData::<I, O, S>::from_node(self.node))
    }

    /// `mon->flags |= flags` on this half only, as `mdp->origin.flags |= monitor_oflags` of a
    /// pending spawn request (dist.c erts_internal_dist_spawn_request_4).
    pub fn add_flags(&mut self, flags: u32) {
        debug_assert_eq!(flags & node_flag::RESERVED, 0);
        set_node_flags(self.node, node_flags(self.node) | flags);
    }

    pub fn view_mut(&mut self) -> MonitorMut<'_, I, O, S> {
        MonitorMut {
            node: self.node,
            _monitor: PhantomData,
        }
    }

    /// The origin state; `None` on a target half.
    pub fn state(&self) -> Option<OriginMonitor> {
        self.view().origin_state()
    }

    #[cfg(test)]
    /// Whether `self` and `other` are the two halves of one monitor.
    pub fn is_other_half_of(&self, other: &Self) -> bool {
        self.node != other.node && node_to_main(self.node) == node_to_main(other.node)
    }

    /// Releases both halves after a local demonitor removed each from its owning table.
    // Port of erts/emulator/beam/erl_monitor_link.h:1519 (ERTS_GLB_INLINE
    // erts_monitor_release_both), OTP-29.1.1.
    #[inline]
    pub fn release_both(origin: Self, target: Self) {
        debug_assert!(!origin.view().is_target());
        debug_assert!(target.view().is_target());
        debug_assert_eq!(node_to_main(origin.node), node_to_main(target.node));
        let origin = origin.into_node();
        let _ = target.into_node();
        raw::release_monitor::<I, O, S>(origin, 2);
    }
}

/// A borrowed monitor half.
pub struct MonitorRef<'a, I: MonitorDataPart, O: MonitorDataPart, S = ()> {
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
    /// Registration count stored in the origin node monitor.
    // Port of erts/emulator/beam/dist.c (erts_monitor_nodes, mdep->u.refc).
    pub fn nodes_monitor_count(self) -> usize {
        raw::nodes_monitor_count(self).get()
    }

    /// The number of `monitor_node` registrations on this origin for its connection.
    pub fn node_monitor_count(self) -> usize {
        assert_eq!(self.kind(), node_type::MONITOR_NODE);
        raw::node_monitor_count(self).get()
    }

    /// The option key in the origin half for this target node monitor.
    // Port of erts/emulator/beam/dist.c (save_nodes_monitor).
    pub fn nodes_monitor_key(self) -> Term {
        assert!(self.kind() == node_type::MONITOR_NODES && self.is_target());
        node_other(raw::origin_node(MonitorData::<I, O, S>::from_node(
            self.node,
        )))
    }

    pub fn kind(self) -> u32 {
        node_flags(self.node) & node_flag::TYPE_MASK
    }

    pub fn is_target(self) -> bool {
        node_flags(self.node) & node_flag::TARGET != 0
    }

    pub fn suspend_state(self) -> &'a std::sync::atomic::AtomicUsize {
        debug_assert_eq!(self.kind(), node_type::MONITOR_SUSPEND);
        raw::suspend_state(node_to_main(self.node).cast())
    }

    /// `other.item`: the far end.
    pub fn other(self) -> Term {
        node_other(self.node)
    }

    /// `other.ptr` of an `ERTS_MON_TYPE_RESOURCE` target half.
    pub fn resource(self) -> NonNull<()> {
        assert!(self.is_target() && self.kind() == node_type::MONITOR_RESOURCE);
        raw::resource_ptr(self.node)
    }

    /// `erts_monitor_size(mon)`: this half's share of the monitor block and its extended data.
    // Port of erts/emulator/beam/erl_monitor_link.c:1205 (erts_monitor_size), OTP-29.1.1.
    pub fn size(self) -> usize {
        let data = MonitorData::<I, O, S>::from_node(self.node);
        let flags = self.flags();
        use arinsal_alloc::typed::ErtsAlcType;
        use std::mem::size_of;
        let size = match raw::monitor_alloc_type(flags) {
            ErtsAlcType::MONITOR => size_of::<MonitorDataHeap<I, O, S>>(),
            ErtsAlcType::MONITOR_TAG => size_of::<MonitorDataTagged<I, O, S>>(),
            ErtsAlcType::MONITOR_SUSPEND => size_of::<MonitorSuspend<I, O, S>>(),
            ErtsAlcType::ALIAS => size_of::<MonitorData<I, O, S>>(),
            ErtsAlcType::MONITOR_EXT => {
                let other_words = if self.spawn_pending() {
                    raw::EXTERNAL_PID_HEAP_SIZE
                } else {
                    arinsal_term::size_object(node_other(raw::origin_node(data)))
                };
                let origin_words = if self.kind() == node_type::MONITOR_RESOURCE {
                    0
                } else {
                    arinsal_term::size_object(node_other(raw::target_node(data)))
                };
                let words = other_words
                    + arinsal_term::size_object(data.reference)
                    + origin_words
                    + usize::from(flags & node_flag::TAG != 0);
                size_of::<MonitorDataExtended<I, O, S>>() + words * size_of::<u64>()
            }
            _ => unreachable!("monitor allocation type"),
        };
        size / data.reference_count.load(AtomicOrdering::Relaxed) as usize
    }

    pub fn reference(self) -> u64 {
        unique::ordinary_ref_key(
            self.reference_term()
                .local_ref_numbers()
                .expect("local reference"),
        )
    }

    pub fn reference_term(self) -> Term {
        MonitorData::<I, O, S>::from_node(self.node).reference
    }

    // Port of erts/emulator/beam/erl_monitor_link.h (ERTS_ML_STATE_ALIAS_*), OTP-29.1.1.
    pub fn alias_mode(self) -> Option<AliasMode> {
        match node_flags(self.node) & node_flag::STATE_ALIAS_MASK {
            node_flag::STATE_ALIAS_UNALIAS => Some(AliasMode::ExplicitUnalias),
            node_flag::STATE_ALIAS_DEMONITOR => Some(AliasMode::Demonitor),
            node_flag::STATE_ALIAS_ONCE => Some(AliasMode::ReplyDemonitor),
            _ => None,
        }
    }

    pub fn spawn_pending(self) -> bool {
        node_flags(self.node) & node_flag::SPAWN_PENDING != 0
    }

    /// `mon->flags`.
    pub fn flags(self) -> u32 {
        node_flags(self.node)
    }

    /// `ERTS_ML_FLG_PRIO_ML`: a priority monitor, its DOWN is a priority message.
    pub fn prio_ml(self) -> bool {
        node_flags(self.node) & node_flag::PRIO_ML != 0
    }

    pub fn info(self) -> Self {
        self
    }

    #[cfg(test)]
    fn tag(self) -> Option<Term> {
        let flags = self.flags();
        (flags & node_flag::TAG != 0).then(|| raw::monitor_tag::<I, O, S>(self.node, flags).term())
    }

    /// Publish the tagged monitor's saved term in a DOWN under the receiver's MAIN lock.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c (save_heap_frag_eterm), OTP-29.1.1.
    pub fn take_down_tag(self) -> (Term, Option<arinsal_term::message::NodeFragment>) {
        let flags = self.flags();
        if flags & node_flag::TAG != 0 {
            raw::monitor_tag::<I, O, S>(self.node, flags).take()
        } else {
            (Term::atom(arinsal_term::atoms::DOWN), None)
        }
    }

    /// Copy the tagged monitor's saved term without removing it, for persistent monitors
    /// (`ERTS_MON_TYPE_TIME_OFFSET`).
    // Port of erts/emulator/beam/erl_proc_sig_queue.c (handle_persistent_mon_msg), OTP-29.1.1.
    pub fn copy_persistent_tag(
        self,
    ) -> Option<(Term, Option<arinsal_term::message::NodeFragment>)> {
        let flags = self.flags();
        (flags & node_flag::TAG != 0).then(|| raw::monitor_tag::<I, O, S>(self.node, flags).copy())
    }

    pub fn port_name(self) -> Option<arinsal_term::Atom> {
        (self.flags() & node_flag::NAME != 0)
            .then(|| raw::monitor_ext_name::<I, O, S>(self.node).term().as_atom())
            .flatten()
    }

    pub fn name(self) -> Option<&'static str> {
        Some(arinsal_term::global_atoms().entry(self.port_name()?)?.name)
    }

    pub fn dist(self) -> &'a std::sync::Arc<MonLnkDist> {
        raw::monitor_ext::<I, O, S>(self.node)
            .dist
            .as_ref()
            .expect("distributed monitor")
    }

    pub fn target(self) -> Term {
        raw::monitor_origin_other::<I, O, S>(self.node)
    }

    pub fn watcher(self) -> Term {
        node_other(raw::target_node(MonitorData::<I, O, S>::from_node(
            self.node,
        )))
    }

    pub fn external_origin(self) -> Option<Self> {
        (self.kind() == node_type::MONITOR_DIST_PROC
            && !self.watcher().is_pid()
            && self.watcher().classify() == arinsal_term::TermKind::Pid)
            .then_some(self)
    }

    pub fn dist_target(self) -> Option<Self> {
        (self.kind() == node_type::MONITOR_DIST_PROC
            && raw::monitor_ext::<I, O, S>(self.node).dist.is_some()
            && self.external_origin().is_none())
        .then_some(self)
    }

    pub fn reply_tag(self) -> Option<Term> {
        self.spawn_pending()
            .then(|| raw::monitor_ext_name::<I, O, S>(self.node).term())
    }

    pub fn set_item(self, result: Term) {
        raw::set_spawn_result::<I, O, S>(self.node, result);
    }

    pub fn reset_waiter(self) {
        raw::reset_spawn_waiter::<I, O, S>(self.node);
    }

    /// Origin-side classification from the monitor type and endpoint.
    pub fn origin_state(self) -> Option<OriginMonitor> {
        if self.is_target() {
            return None;
        }
        Some(match self.kind() {
            node_type::MONITOR_PROC => OriginMonitor::Process(OriginHalf),
            node_type::MONITOR_DIST_PROC => OriginMonitor::Distributed,
            node_type::MONITOR_PORT if self.other().is_pid() => OriginMonitor::PortOrigin,
            node_type::MONITOR_PORT => OriginMonitor::Port {
                port_id: self.other().is_port().then_some(self.other()),
                name: self.port_name(),
            },
            node_type::MONITOR_DIST_PORT => OriginMonitor::DistPort {
                object: self.other(),
            },
            node_type::MONITOR_ALIAS => OriginMonitor::Alias,
            node_type::MONITOR_RESOURCE => OriginMonitor::Resource,
            node_type::MONITOR_TIME_OFFSET => OriginMonitor::TimeOffset,
            _ => return None,
        })
    }
}

/// A mutably borrowed monitor half.
pub struct MonitorMut<'a, I: MonitorDataPart, O: MonitorDataPart, S = ()> {
    node: NodePtr,
    _monitor: PhantomData<&'a mut Monitor<I, O, S>>,
}

impl<'a, I: MonitorDataPart, O: MonitorDataPart, S> MonitorMut<'a, I, O, S> {
    /// Take the pending spawn's `u.name` and restore the name slot to NIL.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c (handle_dist_spawn_reply,
    // get_heap_frag_eterm), OTP-29.1.1.
    pub fn take_spawn_reply_tag(&mut self) -> (Term, Option<arinsal_term::message::NodeFragment>) {
        debug_assert!(self.info().spawn_pending() && !self.info().is_target());
        raw::monitor_ext_name::<I, O, S>(self.node).take()
    }

    /// Increase the subscription count on the origin half, returning its old value.
    // Port of erts/emulator/beam/dist.c (erts_monitor_nodes, mdep->u.refc).
    pub fn increment_nodes_monitor(&mut self) -> usize {
        let count = raw::nodes_monitor_count::<I, O, S>(self.info());
        count.replace(count.get() + 1)
    }

    /// `mon->flags = (mon->flags | set) & ~clear` on this half (bif.c spawn_request_abandon_1,
    /// erl_proc_sig_queue.c handle_dist_spawn_reply).
    pub fn update_flags(&mut self, set: u32, clear: u32) {
        debug_assert_eq!((set | clear) & node_flag::RESERVED, 0);
        set_node_flags(self.node, (node_flags(self.node) | set) & !clear);
    }

    /// The shared monitor data of this half.
    pub fn info(&self) -> MonitorRef<'_, I, O, S> {
        MonitorRef {
            node: self.node,
            _monitor: PhantomData,
        }
    }
}

type SuspendLookup<'a, I, O, S> = (MonitorRef<'a, I, O, S>, Option<Monitor<I, O, S>>);

type NodesMonitorLookup<'a, I, O, S> = (MonitorMut<'a, I, O, S>, Option<Monitor<I, O, S>>);

impl<I: MonitorDataPart, O: MonitorDataPart, S> MonLnkTree<Monitor<I, O, S>> {
    /// Register the origin under the process MAIN lock and the target on the prepared connection.
    // Port of erts/emulator/beam/dist.c (monitor_node, am_true), OTP-29.1.1.
    pub fn monitor_node(&mut self, pid: Term, node: Term, dist: &std::sync::Arc<MonLnkDist>) {
        let create = || {
            let (origin, target) = Monitor::create(
                node_type::MONITOR_NODE,
                MonitorReference::ordinary(Term::NIL),
                pid,
                node,
                Term::NIL,
                None,
            );
            origin.set_dist(dist.clone());
            (origin, target)
        };
        let mut target = None;
        let (mut current, _) = self.lookup_create_node(node, || {
            let (origin, created_target) = create();
            target = Some(created_target);
            origin
        });
        if let Some(target) = target {
            assert!(
                dist.monitor_insert(target).is_ok(),
                "entry lock protects the connection"
            );
        } else if Self::node_monitor_view(current).dist().connection_id != dist.connection_id {
            let (replacement, target) = create();
            assert!(
                dist.monitor_insert(target).is_ok(),
                "entry lock protects the connection"
            );
            let replacement = replacement.into_node();
            let mut subtable = raw::node_monitor_subtable::<I, O, S>(current);
            raw::set_node_monitor_subtable::<I, O, S>(current, None);
            raw::init_tree_links(replacement);
            self.replace_node(current, replacement);
            dl_list_insert(&mut subtable, current);
            set_node_flags(current, node_flags(current) | node_flag::IN_SUBTABLE);
            set_node_flags(replacement, node_flags(replacement) | node_flag::IN_TABLE);
            raw::set_node_monitor_subtable::<I, O, S>(replacement, subtable);
            current = replacement;
        }
        let count = raw::node_monitor_count(Self::node_monitor_view(current));
        count.set(count.get() + 1);
    }

    /// Drop one registration and detach the pair when the current monitor reaches zero.
    // Port of erts/emulator/beam/dist.c (monitor_node, am_false), OTP-29.1.1.
    pub fn demonitor_node(&mut self, node: Term) {
        if let Some(origin) = self.lookup_node(node) {
            let count = raw::node_monitor_count(Self::node_monitor_view(origin));
            count.set(count.get() - 1);
            if count.get() == 0 {
                let (origin, _) = self.remove_node_monitor(origin);
                origin.release_node_monitor();
            }
        }
    }

    /// Unlink the exact origin carried by the DOWN, even after a later connection was registered.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c (handle_nodedown), OTP-29.1.1.
    pub fn remove_node_monitor_down(
        &mut self,
        target: &Monitor<I, O, S>,
    ) -> (Monitor<I, O, S>, i32) {
        let origin = target.down_origin().expect("active node monitor origin");
        self.remove_node_monitor(origin.node)
    }

    fn remove_node_monitor(&mut self, origin: NodePtr) -> (Monitor<I, O, S>, i32) {
        if node_flags(origin) & node_flag::IN_SUBTABLE != 0 {
            let current = self
                .lookup_node(node_other(origin))
                .expect("top of node subtable");
            let mut subtable = raw::node_monitor_subtable::<I, O, S>(current);
            dl_list_delete(&mut subtable, origin);
            raw::set_node_monitor_subtable::<I, O, S>(current, subtable);
            set_node_flags(
                origin,
                node_flags(origin) & !(node_flag::IN_SUBTABLE | node_flag::IN_TABLE),
            );
            return (
                Monitor {
                    node: origin,
                    _data: PhantomData,
                },
                4,
            );
        }
        let mut subtable = raw::node_monitor_subtable::<I, O, S>(origin);
        let Some(first) = subtable else {
            return (self.remove_origin_node(origin), 1);
        };
        let previous = list_links(first).prev.expect("node monitor subtable tail");
        dl_list_delete(&mut subtable, previous);
        set_node_flags(previous, node_flags(previous) & !node_flag::IN_SUBTABLE);
        raw::set_node_monitor_subtable::<I, O, S>(previous, subtable);
        raw::set_node_monitor_subtable::<I, O, S>(origin, None);
        raw::init_tree_links(previous);
        self.replace_node(origin, previous);
        set_node_flags(origin, node_flags(origin) & !node_flag::IN_TABLE);
        (
            Monitor {
                node: origin,
                _data: PhantomData,
            },
            3,
        )
    }

    fn node_monitor_view<'a>(node: NodePtr) -> MonitorRef<'a, I, O, S> {
        MonitorRef {
            node,
            _monitor: PhantomData,
        }
    }

    /// Find a node subscription by its option word, or make its two monitor halves.
    // Port of erts/emulator/beam/erl_monitor_link.c:669 (erts_monitor_tree_lookup_create).
    pub fn nodes_monitor_lookup_create(
        &mut self,
        origin: Term,
        key: Term,
    ) -> NodesMonitorLookup<'_, I, O, S> {
        let mut target_half = None;
        let (node, _) = self.lookup_create_node(key, || {
            let (origin, target) = Monitor::create(
                node_type::MONITOR_NODES,
                MonitorReference::ordinary(Term::NIL),
                origin,
                key,
                Term::NIL,
                None,
            );
            target_half = Some(target);
            origin
        });
        (
            MonitorMut {
                node,
                _monitor: PhantomData,
            },
            target_half,
        )
    }

    /// Look up the suspender's origin half by its PID key.
    // Port of erts/emulator/beam/erl_monitor_link.c (erts_monitor_tree_lookup), OTP-29.1.1.
    pub fn suspend_lookup(&self, pid: Term) -> Option<MonitorRef<'_, I, O, S>> {
        let node = self.lookup_node(pid)?;
        Some(MonitorRef {
            node,
            _monitor: PhantomData,
        })
    }

    /// Find a suspend origin or create and insert it at the missing tree edge.
    // Port of erts/emulator/beam/erl_monitor_link.c (erts_monitor_tree_lookup_create), OTP-29.1.1.
    pub fn suspend_lookup_create(
        &mut self,
        origin: Term,
        target: Term,
    ) -> SuspendLookup<'_, I, O, S> {
        let mut target_half = None;
        let (node, _) = self.lookup_create_node(target, || {
            let (origin, target) = Monitor::create(
                node_type::MONITOR_SUSPEND,
                MonitorReference::ordinary(Term::NIL),
                origin,
                target,
                Term::NIL,
                None,
            );
            target_half = Some(target);
            origin
        });
        (
            MonitorRef {
                node,
                _monitor: PhantomData,
            },
            target_half,
        )
    }

    pub fn remove_suspend(&mut self, pid: Term) -> Option<Monitor<I, O, S>> {
        let node = self.lookup_node(pid)?;
        Some(self.remove_origin_node(node))
    }

    pub fn remove_suspend_origin_of(
        &mut self,
        target: &Monitor<I, O, S>,
    ) -> Option<Monitor<I, O, S>> {
        target
            .down_origin()
            .map(|origin| self.remove_origin_node(origin.node))
    }

    /// Delete the origin identified by an immediate DOWN under the receiver's MAIN lock.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c (erts_proc_sig_handle_incoming,
    // ERTS_SIG_Q_OP_MONITOR_DOWN), OTP-29.1.1.
    pub fn remove_down_origin(&mut self, target: &Monitor<I, O, S>) -> Monitor<I, O, S> {
        let node = target.down_origin().expect("active DOWN origin").node;
        self.remove_origin_node(node)
    }

    fn remove_origin_node(&mut self, node: NodePtr) -> Monitor<I, O, S> {
        self.delete_node(node);
        set_node_flags(node, node_flags(node) & !node_flag::IN_TABLE);
        Monitor::from_node(ContainedNode {
            node,
            _handle: PhantomData,
        })
    }

    /// The monitor-tree part of bif.c `demonitor`: look up `ref`, refuse a target half
    /// (`am_badarg`), an alias or a pending spawn (`am_false`), then delete the origin, or
    /// replace it with an alias of the same reference when its alias state is
    /// `ERTS_ML_STATE_ALIAS_UNALIAS` (the state and `ERTS_ML_FLG_PRIO_ALIAS` move to the alias).
    // Port of erts/emulator/beam/bif.c (demonitor), OTP-29.1.1.
    pub fn demonitor_delete(
        &mut self,
        reference: Term,
        creator: Term,
    ) -> Result<Monitor<I, O, S>, Term> {
        let Some(node) = self.lookup_node(reference) else {
            return Err(Term::atom(arinsal_term::atoms::FALSE));
        };
        let flags = node_flags(node);
        if flags & node_flag::TARGET != 0 {
            return Err(Term::atom(arinsal_term::atoms::BADARG));
        }
        if flags & node_flag::TYPE_MASK == node_type::MONITOR_ALIAS
            || flags & node_flag::SPAWN_PENDING != 0
        {
            return Err(Term::atom(arinsal_term::atoms::FALSE));
        }
        self.delete_node(node);
        if flags & node_flag::STATE_ALIAS_MASK == node_flag::STATE_ALIAS_UNALIAS {
            let add_flags = flags & (node_flag::STATE_ALIAS_MASK | node_flag::PRIO_ALIAS);
            let alias = Monitor::create_alias(
                MonitorReference {
                    term: reference,
                    flags: add_flags | (flags & node_flag::PID_REF),
                },
                creator,
            );
            set_node_flags(node, flags & !(add_flags | node_flag::IN_TABLE));
            self.insert(alias);
        } else {
            set_node_flags(node, flags & !node_flag::IN_TABLE);
        }
        Ok(Monitor::from_node(ContainedNode {
            node,
            _handle: PhantomData,
        }))
    }

    /// Take the target half of `origin`'s monitor out of this tree, if it is here: the
    /// `ERTS_MON_TYPE_DIST_PROC` case of a demonitor signal carrying the origin half.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c:6229
    // (`erts_proc_sig_handle_incoming`, ERTS_SIG_Q_OP_DEMONITOR), OTP-29.1.1.
    pub fn remove_target_of(&mut self, origin: &Monitor<I, O, S>) -> Option<Monitor<I, O, S>> {
        let target = origin.target_node();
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
    pub fn get(&self, reference: Term) -> Option<MonitorRef<'_, I, O, S>> {
        self.lookup_node(reference).map(|node| MonitorRef {
            node,
            _monitor: PhantomData,
        })
    }

    pub fn get_mut(&mut self, reference: Term) -> Option<MonitorMut<'_, I, O, S>> {
        self.lookup_node(reference).map(|node| MonitorMut {
            node,
            _monitor: PhantomData,
        })
    }

    /// Deactivate the alias at `reference` and report whether it was a priority alias.
    // Port of erts/emulator/beam/bif.c (unalias_1), OTP-29.1.1.
    pub fn clear_alias(&mut self, reference: Term) -> Option<bool> {
        let node = self.lookup_node(reference)?;
        let flags = node_flags(node);
        if flags & node_flag::STATE_ALIAS_MASK == 0 {
            return None;
        }
        let mut updated = flags & !(node_flag::STATE_ALIAS_MASK | node_flag::PRIO_ALIAS);
        if flags & node_flag::TYPE_MASK == node_type::MONITOR_ALIAS {
            self.delete_node(node);
            updated &= !node_flag::IN_TABLE;
            set_node_flags(node, updated);
            drop(Monitor::<I, O, S>::from_node(ContainedNode {
                node,
                _handle: PhantomData,
            }));
        } else {
            set_node_flags(node, updated);
        }
        Some(flags & node_flag::PRIO_ALIAS != 0)
    }

    /// Port of erts/emulator/beam/erl_monitor_link.c:710 (`erts_monitor_tree_foreach`), OTP-29.1.1.
    pub fn iter(&self) -> impl Iterator<Item = MonitorRef<'_, I, O, S>> {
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
const ILINK_ALC_TYPE: u32 = arinsal_alloc::typed::ErtsAlcType::LINK.number();

/// Distribution state attached to an external link or monitor (`ErtsMonLnkDist`): the
/// connection the dist half was inserted in, or the dead-dist record of a link made while the
/// node was not alive or not connected.
pub struct MonLnkDist {
    /// `nodename`: the node name atom index.
    pub nodename: u32,
    /// `connection_id`; `!0` until a connection sets it.
    pub connection_id: u32,
    /// `mtx` protecting the live connection and its roots.
    alive: std::sync::Mutex<bool>,
    roots: raw::MonLnkDistRoots,
}

/// The roots of `ErtsMonLnkDist`, accessed under `mtx` until cleanup takes ownership.
#[derive(Default)]
struct MonLnkDistRoots {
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

pub use raw::{MonLnkListYieldState, MonLnkTreeYieldState};

/// The detached `ErtsMonLnkDist` reference owned by the connection cleanup callback.
pub struct MonLnkDistCleanup(std::sync::Arc<MonLnkDist>);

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
    pub fn new(nodename: u32) -> Self {
        Self::with_connection(nodename, !0)
    }

    /// `erts_mon_link_dist_create` followed by `mld->connection_id = dep->connection_id`
    /// (erl_node_tables.c, erts_set_dist_entry_pending).
    pub fn with_connection(nodename: u32, connection_id: u32) -> Self {
        Self {
            nodename,
            connection_id,
            alive: std::sync::Mutex::new(true),
            roots: raw::MonLnkDistRoots::default(),
        }
    }

    /// The dead-dist record of a monitor made while the node is not alive or not connected.
    // Port of erts/emulator/beam/erl_monitor_link.c (erts_monitor_set_dead_dist), OTP-29.1.1.
    pub fn dead(nodename: u32) -> Self {
        let dist = Self::new(nodename);
        *dist.lock() = false;
        dist
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, bool> {
        self.alive
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// `mld->alive`.
    #[cfg(test)]
    pub fn is_alive(&self) -> bool {
        *self.lock()
    }

    /// Close the detached connection to further monitor and link insertions.
    // Port of erts/emulator/beam/dist.c (schedule_con_monitor_link_seq_cleanup), OTP-29.1.1.
    pub fn mark_dead(self: std::sync::Arc<Self>) -> MonLnkDistCleanup {
        assert!(std::mem::replace(&mut *self.lock(), false));
        MonLnkDistCleanup(self)
    }

    /// Port of erts/emulator/beam/erl_monitor_link.h (erts_monitor_dist_insert), OTP-29.1.1:
    /// put a monitor half into the connection unless it is dead, in which case the half comes
    /// back. An origin half by name goes into `orig_name_monitors`, any other into `monitors`.
    pub fn monitor_insert<I: MonitorDataPart, O: MonitorDataPart, S>(
        &self,
        monitor: Monitor<I, O, S>,
    ) -> Result<(), Monitor<I, O, S>> {
        let alive = self.lock();
        if !*alive {
            return Err(monitor);
        }
        self.roots.with_live(&alive, |roots| {
            if node_flags(monitor.node) & (node_flag::NAME | node_flag::TARGET) == node_flag::NAME {
                let mut tree = MonLnkTree::<Monitor<I, O, S>> {
                    root: roots.orig_name_monitors.take(),
                    _handles: PhantomData,
                };
                tree.insert(monitor);
                roots.orig_name_monitors = tree.root.take();
            } else {
                let node = monitor.into_node();
                dl_list_insert(&mut roots.monitors, node);
                set_node_flags(node, node_flags(node) | node_flag::IN_TABLE);
            }
            Ok(())
        })
    }

    /// Port of erts/emulator/beam/erl_monitor_link.h (erts_monitor_dist_delete), OTP-29.1.1,
    /// on the other half of `monitor`: when the connection is alive and holds that half, it
    /// comes out and passes to the caller.
    pub fn monitor_delete_other<I: MonitorDataPart, O: MonitorDataPart, S>(
        &self,
        monitor: &Monitor<I, O, S>,
    ) -> Option<Monitor<I, O, S>> {
        let data = MonitorData::<I, O, S>::from_node(monitor.node);
        let other = if monitor.view().is_target() {
            raw::origin_node(data)
        } else {
            raw::target_node(data)
        };
        let alive = self.lock();
        if !*alive {
            return None;
        }
        let flags = node_flags(other);
        if flags & node_flag::IN_TABLE == 0 {
            return None;
        }
        self.roots.with_live(&alive, |roots| {
            if flags & (node_flag::NAME | node_flag::TARGET) == node_flag::NAME {
                let mut tree = MonLnkTree::<Monitor<I, O, S>> {
                    root: roots.orig_name_monitors.take(),
                    _handles: PhantomData,
                };
                tree.delete_node(other);
                roots.orig_name_monitors = tree.root.take();
            } else {
                dl_list_delete(&mut roots.monitors, other);
            }
        });
        set_node_flags(other, flags & !node_flag::IN_TABLE);
        Some(Monitor::from_node(ContainedNode {
            node: other,
            _handle: PhantomData,
        }))
    }

    /// `erts_monitor_tree_lookup` and `erts_monitor_tree_delete` of `orig_name_monitors`
    /// under `mtx`, when the connection is alive (dist.c DOP_DEMONITOR_P by name).
    pub fn name_monitor_remove<I: MonitorDataPart, O: MonitorDataPart, S>(
        &self,
        reference: Term,
    ) -> Option<Monitor<I, O, S>> {
        let alive = self.lock();
        if !*alive {
            return None;
        }
        self.roots.with_live(&alive, |roots| {
            let mut tree = MonLnkTree::<Monitor<I, O, S>> {
                root: roots.orig_name_monitors.take(),
                _handles: PhantomData,
            };
            let monitor = tree.remove(reference);
            roots.orig_name_monitors = tree.root.take();
            monitor
        })
    }

    /// Run `f` on `dist_pend_spawn_exit` under `mtx` when the connection is alive (`None`
    /// otherwise): the tree operations of dist.c erts_dist_pend_spawn_exit_parent_setup,
    /// erts_dist_pend_spawn_exit_parent_wait, erts_dist_pend_spawn_exit_delete and
    /// dist_pend_spawn_exit_save_child_result.
    pub fn with_pend_spawn_exit<I: MonitorDataPart, O: MonitorDataPart, S, R>(
        &self,
        f: impl FnOnce(&mut MonLnkTree<Monitor<I, O, S>>) -> R,
    ) -> Option<R> {
        let alive = self.lock();
        if !*alive {
            return None;
        }
        self.roots.with_live(&alive, |roots| {
            let mut tree = MonLnkTree::<Monitor<I, O, S>> {
                root: roots.dist_pend_spawn_exit.take(),
                _handles: PhantomData,
            };
            let result = f(&mut tree);
            roots.dist_pend_spawn_exit = tree.root.take();
            Some(result)
        })
    }
}

impl MonLnkDistCleanup {
    /// Walk `mld->links` after the connection marked `mld` dead.
    // Port of erts/emulator/beam/erl_monitor_link.c (erts_link_list_foreach_delete_yielding).
    pub fn links_foreach_delete_yielding(
        &mut self,
        cursor: &mut MonLnkListYieldState,
        reds: isize,
        f: impl FnMut(Link) -> isize,
    ) -> isize {
        raw::with_dead_roots(self, |roots| {
            list_foreach_delete_yielding(&mut roots.links, cursor, reds, f)
        })
    }

    /// Walk `mld->monitors` after the connection marked `mld` dead.
    // Port of erts/emulator/beam/erl_monitor_link.c (erts_monitor_list_foreach_delete_yielding).
    pub fn monitors_foreach_delete_yielding<I: MonitorDataPart, O: MonitorDataPart, S>(
        &mut self,
        cursor: &mut MonLnkListYieldState,
        reds: isize,
        f: impl FnMut(Monitor<I, O, S>) -> isize,
    ) -> isize {
        raw::with_dead_roots(self, |roots| {
            list_foreach_delete_yielding(&mut roots.monitors, cursor, reds, f)
        })
    }

    /// Walk `mld->orig_name_monitors` in the tree's delete order.
    // Port of erts/emulator/beam/dist.c (con_monitor_link_seq_cleanup), OTP-29.1.1.
    pub fn name_monitors_foreach_delete_yielding<I: MonitorDataPart, O: MonitorDataPart, S>(
        &mut self,
        cursor: &mut Option<MonLnkTreeYieldState<Monitor<I, O, S>>>,
        reds: isize,
        f: impl FnMut(Monitor<I, O, S>) -> isize,
    ) -> isize {
        raw::with_dead_roots(self, |roots| {
            tree_foreach_delete_yielding(&mut roots.orig_name_monitors, cursor, reds, f)
        })
    }

    /// Walk `mld->dist_pend_spawn_exit` in the tree's delete order.
    // Port of erts/emulator/beam/dist.c (con_monitor_link_seq_cleanup), OTP-29.1.1.
    pub fn pend_spawn_exit_foreach_delete_yielding<I: MonitorDataPart, O: MonitorDataPart, S>(
        &mut self,
        cursor: &mut Option<MonLnkTreeYieldState<Monitor<I, O, S>>>,
        reds: isize,
        f: impl FnMut(Monitor<I, O, S>) -> isize,
    ) -> isize {
        raw::with_dead_roots(self, |roots| {
            tree_foreach_delete_yielding(&mut roots.dist_pend_spawn_exit, cursor, reds, f)
        })
    }
}

// Port of erts/emulator/beam/erl_monitor_link.c (ml_dl_list_foreach_delete_yielding), OTP-29.1.1.
fn list_foreach_delete_yielding<H: NodeHandle>(
    list: &mut Option<NodePtr>,
    cursor: &mut MonLnkListYieldState,
    mut reds: isize,
    mut f: impl FnMut(H) -> isize,
) -> isize {
    if let Some(first) = *list {
        let mut node = cursor.0.unwrap_or(first);
        loop {
            let next = list_links(node).next.expect("circular list");
            set_node_flags(node, node_flags(node) & !node_flag::IN_TABLE);
            reds -= f(H::from_node(ContainedNode {
                node,
                _handle: PhantomData,
            }));
            if next == first {
                break;
            }
            if reds <= 0 {
                cursor.0 = Some(next);
                return 0;
            }
            node = next;
        }
    }
    cursor.0 = None;
    *list = None;
    reds.max(1)
}

// Port of erts/emulator/beam/erl_monitor_link.c (ml_rbt_foreach_delete_yielding), OTP-29.1.1.
fn tree_foreach_delete_yielding<H: NodeHandle>(
    root: &mut Option<NodePtr>,
    cursor: &mut Option<MonLnkTreeYieldState<H>>,
    reds: isize,
    f: impl FnMut(H) -> isize,
) -> isize {
    let mut first = TreeDeleteYieldState {
        root: root.take(),
        node: None,
        up: 0,
        _handles: PhantomData,
    };
    let state = cursor
        .as_mut()
        .map_or(&mut first, MonLnkTreeYieldState::state_mut);
    let remaining = state.foreach_destroy_yielding(reds, f);
    if remaining > 0 {
        *cursor = None;
    } else if cursor.is_none() {
        *cursor = Some(MonLnkTreeYieldState::new(first));
    }
    remaining
}

/// `ErtsMonLnkYieldState`, with the root and `rbt_ystate` restart position.
#[repr(C)]
struct TreeDeleteYieldState<H: NodeHandle> {
    root: Option<NodePtr>,
    node: Option<NodePtr>,
    up: i32,
    _handles: PhantomData<H>,
}

impl<H: NodeHandle> TreeDeleteYieldState<H> {
    // Port of erts/emulator/beam/erl_rbtree.h (foreach_unordered__, destroying and yielding).
    fn foreach_destroy_yielding(
        &mut self,
        mut reds: isize,
        mut f: impl FnMut(H) -> isize,
    ) -> isize {
        let mut node = match self.node {
            Some(node) => {
                debug_assert_eq!(self.up, 1);
                node
            }
            None => {
                let Some(root) = self.root else { return reds };
                first_postorder(root)
            }
        };
        loop {
            let next = next_postorder(node);
            // Record the restart before handing ownership of this node to the callback.
            self.node = next;
            self.up = i32::from(next.is_some());
            if next.is_none() {
                self.root = None;
            }
            set_node_flags(node, node_flags(node) & !node_flag::IN_TABLE);
            reds -= f(H::from_node(ContainedNode {
                node,
                _handle: PhantomData,
            }));
            let Some(next) = next else {
                return reds.max(1);
            };
            if reds <= 0 {
                return 0;
            }
            node = next;
        }
    }
}

impl<H: NodeHandle> Drop for TreeDeleteYieldState<H> {
    fn drop(&mut self) {
        self.foreach_destroy_yielding(isize::MAX, |handle| {
            drop(handle);
            0
        });
    }
}

/// `erts_ml_dl_list_insert__`: append `node` before the first node of a circular list.
fn dl_list_insert(first: &mut Option<NodePtr>, node: NodePtr) {
    match *first {
        None => {
            raw::init_list_links(node, node, node);
            *first = Some(node);
        }
        Some(head) => {
            let last = list_links(head).prev.expect("circular list");
            raw::init_list_links(node, head, last);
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
pub struct Link {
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
            arinsal_alloc::typed::erts_free(
                arinsal_alloc::typed::ErtsAlcType::LINK,
                node_to_main(self.node).cast(),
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
    pub fn create(kind: u32, other: Term, flags: u32) -> Self {
        debug_assert!((node_type::LINK_PROC..=node_type::LINK_DIST_PORT).contains(&kind));
        debug_assert_eq!(flags & node_flag::RESERVED, 0);
        debug_assert!(other.is_immed());
        // Port of erts/emulator/beam/erl_monitor_link.h (erts_link_internal_create):
        // erts_alloc(ERTS_ALC_T_LINK, sizeof(ErtsILink)), no reference count.
        let data = arinsal_alloc::typed::FixAllocBox::<ILink, ILINK_ALC_TYPE>::new_with(|| ILink {
            link: MonLnkNode::new(
                MonitorOther { item: other },
                0,
                offset_of!(MonLnkNode, other),
                kind | flags,
            ),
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
    pub fn create_external(kind: u32, this: Term, other: Term) -> (Self, Self) {
        debug_assert!(kind == node_type::LINK_DIST_PROC || kind == node_type::LINK_DIST_PORT);
        debug_assert!(this.is_immed());
        let flags = node_flag::EXTENDED | kind;
        let (proc_half, dist_half) = raw::alloc_external_link(ELink {
            proc_half: MonLnkNode::new(
                MonitorOther {
                    item: Term::NON_VALUE,
                },
                offset_of!(ELink, proc_half),
                offset_of!(MonLnkNode, other),
                flags,
            ),
            dist_half: MonLnkNode::new(
                MonitorOther { item: this },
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
    pub fn release_both(first: Self, second: Self) {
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
    pub fn dist_insert(self, dist: &std::sync::Arc<MonLnkDist>) -> Result<(), Self> {
        let elink = elink_of(self.node).expect("dist insert of an external link");
        debug_assert_eq!(
            node_flags(self.node) & node_flag::TYPE_MASK,
            node_type::LINK_DIST_PROC
        );
        let alive = dist.lock();
        if !*alive {
            return Err(self);
        }
        // SAFETY: the dist half is not published yet, so nothing reads `dist` meanwhile.
        unsafe {
            debug_assert!((*elink.as_ptr()).dist.is_none());
            (*elink.as_ptr()).dist = Some(dist.clone());
        }
        let node = self.into_node();
        dist.roots.with_live(&alive, |roots| {
            dl_list_insert(&mut roots.links, node);
            set_node_flags(node, node_flags(node) | node_flag::IN_TABLE);
        });
        Ok(())
    }

    /// `erts_link_dist_delete(erts_link_to_other(lnk))` on the proc half of an external link:
    /// whether the dist half left its connection's list now and the list's reference passes
    /// to the caller. An uninserted half has no list owner.
    pub fn dist_delete_other(&self) -> bool {
        let elink = elink_of(self.node).expect("dist delete of an external link");
        // SAFETY: `dist` is written only before the dist half is published.
        let dist = unsafe { (*elink.as_ptr()).dist.as_ref() };
        let Some(dist) = dist else {
            return false;
        };
        // SAFETY: the dist half lives in the same allocation; this forms a field pointer.
        let node =
            unsafe { NonNull::new_unchecked(std::ptr::addr_of_mut!((*elink.as_ptr()).dist_half)) };
        let alive = dist.lock();
        let delete = *alive && node_flags(node) & node_flag::IN_TABLE != 0;
        if delete {
            dist.roots.with_live(&alive, |roots| {
                dl_list_delete(&mut roots.links, node);
                set_node_flags(node, node_flags(node) & !node_flag::IN_TABLE);
            });
        }
        delete
    }

    /// Release the proc half of an external link after [`Link::dist_delete_other`]:
    /// `erts_link_release_both` when the dist half's reference came along, else
    /// `erts_link_release`.
    pub fn release_external(self, other_deleted: bool) {
        let node = self.into_node();
        elink_release(node, if other_deleted { 2 } else { 1 });
    }

    pub fn view(&self) -> LinkRef<'_> {
        LinkRef {
            node: self.node,
            _link: PhantomData,
        }
    }

    pub fn view_mut(&mut self) -> LinkMut<'_> {
        LinkMut {
            node: self.node,
            _link: PhantomData,
        }
    }

    /// Give this half's allocation to an intrusive signal queue.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c (erts_proc_sig_send_link), OTP-29.1.1.
    pub fn into_signal_header(self) -> NonNull<u8> {
        debug_assert_eq!(node_flags(self.node) & node_flag::EXTENDED, 0);
        self.into_node().cast()
    }

    /// Take back a link half whose tree links were overlaid by a signal queue header.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c (erts_proc_sig_handle_incoming), OTP-29.1.1.
    pub fn from_signal_header(header: NonNull<u8>) -> Self {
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
pub struct LinkRef<'a> {
    node: NodePtr,
    _link: PhantomData<&'a Link>,
}

impl<'a> LinkRef<'a> {
    #[cfg(test)]
    pub fn flags(self) -> u32 {
        node_flags(self.node)
    }

    pub fn other(self) -> Term {
        node_other(self.node)
    }

    /// The link type (`ERTS_LNK_TYPE_*`).
    pub fn kind(self) -> u32 {
        node_flags(self.node) & node_flag::TYPE_MASK
    }

    /// `ERTS_ML_FLG_PRIO_ML`: exit signals from the other end are priority messages.
    pub fn is_priority(self) -> bool {
        node_flags(self.node) & node_flag::PRIO_ML != 0
    }

    pub fn unlinking(self) -> u64 {
        // SAFETY: the view borrows the link, so the field is live and not written meanwhile.
        unsafe { ilink_unlinking(self.node).read() }
    }

    /// `erts_link_size(lnk)`: an internal link is one `ErtsLink`; an external link is its
    /// share of the `ErtsELink` block, the inline external pid included.
    // Port of erts/emulator/beam/erl_monitor_link.c:1589 (erts_link_size), OTP-29.1.1.
    pub fn size(self) -> usize {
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
    pub fn is_external(self) -> bool {
        node_flags(self.node) & node_flag::EXTENDED != 0
    }

    /// The external pid of an external link (`erts_link_to_elink(lnk)->ld.proc.other.item`).
    pub fn external_pid(self) -> Option<Term> {
        // SAFETY: the view borrows the link; its inline heap is never written after creation.
        elink_of(self.node).map(|elink| unsafe { elink.as_ref() }.heap.term())
    }

    /// The local pid of an external link (`ld.dist.other.item`).
    pub fn external_local(self) -> Option<Term> {
        // SAFETY: as in `external_pid`.
        elink_of(self.node).map(|elink| unsafe { elink.as_ref().dist_half.other.item })
    }

    /// `elnk->dist`: the connection or dead-dist record of an external link.
    pub fn external_dist(self) -> Option<&'a MonLnkDist> {
        // SAFETY: as in `external_pid`; `dist` is written only through a `LinkMut`.
        elink_of(self.node).and_then(|elink| unsafe { (*elink.as_ptr()).dist.as_deref() })
    }
}

/// A mutably borrowed link.
pub struct LinkMut<'a> {
    node: NodePtr,
    _link: PhantomData<&'a mut Link>,
}

impl LinkMut<'_> {
    pub fn view(&self) -> LinkRef<'_> {
        LinkRef {
            node: self.node,
            _link: PhantomData,
        }
    }

    pub fn set_priority(&mut self, priority: bool) {
        let flags = node_flags(self.node) & !node_flag::PRIO_ML;
        let priority = if priority { node_flag::PRIO_ML } else { 0 };
        set_node_flags(self.node, flags | priority);
    }

    pub fn set_unlinking(&mut self, unlinking: u64) {
        // SAFETY: the view borrows the link exclusively, so nothing else reads the field.
        unsafe { ilink_unlinking(self.node).write(unlinking) }
    }

    /// Port of erts/emulator/beam/erl_monitor_link.c (erts_link_set_dead_dist), OTP-29.1.1.
    pub fn set_dead_dist(&mut self, nodename: u32) {
        let elink = elink_of(self.node).expect("dead dist on an external link");
        debug_assert_eq!(
            node_flags(self.node) & node_flag::TYPE_MASK,
            node_type::LINK_DIST_PROC
        );
        let dist = MonLnkDist::new(nodename);
        *dist.lock() = false;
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
    pub fn get(&self, other: Term) -> Option<LinkRef<'_>> {
        self.lookup_node(other).map(|node| LinkRef {
            node,
            _link: PhantomData,
        })
    }

    pub fn get_mut(&mut self, other: Term) -> Option<LinkMut<'_>> {
        self.lookup_node(other).map(|node| LinkMut {
            node,
            _link: PhantomData,
        })
    }

    /// Port of erts/emulator/beam/erl_monitor_link.c (erts_link_internal_tree_lookup_create),
    /// OTP-29.1.1: the link keyed by `other` and whether `create` had to build and insert it;
    /// one descent whether or not the link exists.
    pub fn lookup_create(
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
    /// keyed by `other` is deleted when `delete` accepts it, with one tree walk. The callback
    /// can clear priority flags or mark an unlink in progress on the node it found.
    // Port of erts/emulator/beam/erl_monitor_link.c (erts_link_tree_lookup,
    // erts_link_tree_delete), OTP-29.1.1, as used by erl_proc_sig_queue.c
    // (handle_unlink / handle_unlink_ack).
    pub fn delete_if(
        &mut self,
        other: Term,
        delete: impl FnOnce(LinkMut<'_>) -> bool,
    ) -> Option<Link> {
        let node = self.lookup_node(other)?;
        if !delete(LinkMut {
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
    pub fn get_external(&self, pid: Term) -> Option<LinkRef<'_>> {
        self.lookup_node(pid).map(|node| LinkRef {
            node,
            _link: PhantomData,
        })
    }

    pub fn get_external_mut(&mut self, pid: Term) -> Option<LinkMut<'_>> {
        self.lookup_node(pid).map(|node| LinkMut {
            node,
            _link: PhantomData,
        })
    }

    pub fn remove_external(&mut self, pid: Term) -> Option<Link> {
        self.remove(pid)
    }

    /// Port of erts/emulator/beam/erl_monitor_link.c (erts_link_external_tree_lookup_create),
    /// OTP-29.1.1: the link to `other`, created and inserted when missing. A created link
    /// comes back with its dist half, which the caller inserts into the dist entry or
    /// releases, as erts does with `&elnk->ld.dist`.
    pub fn lookup_create_external(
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
    pub fn iter(&self) -> impl Iterator<Item = LinkRef<'_>> {
        self.iter_nodes().map(|node| LinkRef {
            node,
            _link: PhantomData,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use similar_asserts::assert_eq;
    use std::collections::BTreeMap;

    fn start_test_allocators() {
        static START: std::sync::Once = std::sync::Once::new();
        START.call_once(|| {
            arinsal_alloc::typed::configure(1, 0).unwrap();
            arinsal_term::init_global_literals();
            arinsal_term::init_atom_table();
        });
    }

    /// The signal value of the monitor tests: a half in transit becomes a handle again.
    struct Half;

    impl arinsal_term::message::SignalHost for Half {
        unsafe fn take_host(_: usize, _: NonNull<u8>) -> Self {
            unreachable!("monitor tests take halves with `take_signal_half`")
        }
    }

    impl HalfSignal<u32, u32> for Half {
        fn from_half(half: Monitor<u32, u32>, _: bool) -> Self {
            drop(half);
            Half
        }

        fn from_link_signal(_: NonNull<u8>) -> Self {
            unreachable!("monitor tests do not materialize link signals")
        }

        fn from_unlink_signal(_: Term, _: u64, _: bool) -> Self {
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
        start_test_allocators();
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
        start_test_allocators();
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
        let mut cleanup = mld.clone().mark_dead();
        let mut cursor = MonLnkListYieldState::default();
        let mut taken = Vec::new();
        let mut collect = |link| {
            taken.push(link);
            1
        };
        assert_eq!(
            cleanup.links_foreach_delete_yielding(&mut cursor, 1, &mut collect),
            0
        );
        assert_eq!(
            cleanup.links_foreach_delete_yielding(&mut cursor, 1, collect),
            1
        );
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
        start_test_allocators();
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
        assert_eq!(
            old.mark_dead().links_foreach_delete_yielding(
                &mut MonLnkListYieldState::default(),
                1,
                |_| panic!("old link survived replacement"),
            ),
            1
        );
        let view = tree.get_external(remote).expect("replaced");
        assert_eq!(view.unlinking(), 0);
        assert_eq!(view.external_dist().map(|d| d.connection_id), Some(2));
        let mut count = 0;
        new.mark_dead().links_foreach_delete_yielding(
            &mut MonLnkListYieldState::default(),
            1,
            |_| {
                count += 1;
                1
            },
        );
        assert_eq!(count, 1);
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
        start_test_allocators();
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
        start_test_allocators();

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
        start_test_allocators();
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
        start_test_allocators();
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
        start_test_allocators();
        let mld = std::sync::Arc::new(MonLnkDist::with_connection(42, 7));
        let mut targets = Vec::new();
        let named = Term::atom(arinsal_term::atoms::UNDEFINED);
        for (reference, name) in [(1_u64, Term::NIL), (2, named), (3, Term::NIL), (4, named)] {
            let (origin, target) = TestMonitor::create(
                node_type::MONITOR_DIST_PROC,
                MonitorReference::ordinary(InlineReference::ordinary(reference).term()),
                Term::NIL,
                pid(11),
                name,
                None,
            );
            assert!(mld.monitor_insert(origin).is_ok());
            targets.push(target);
        }
        // DOP_DEMONITOR_P by name: looked up in the name tree only.
        assert!(
            mld.name_monitor_remove::<u32, u32, ()>(InlineReference::ordinary(1).term())
                .is_none()
        );
        let named = mld
            .name_monitor_remove::<u32, u32, ()>(InlineReference::ordinary(2).term())
            .expect("named");
        assert_eq!(named.view().other(), pid(11));
        assert!(mld.monitor_delete_other(&targets[1]).is_none());
        TestMonitor::release_both(named, targets.remove(1));
        // Demonitor through the target half: removed once.
        let origin = mld.monitor_delete_other(&targets[0]).expect("in the list");
        assert!(mld.monitor_delete_other(&targets[0]).is_none());
        TestMonitor::release_both(origin, targets.remove(0));
        // Connection down: the list (reference 3), then the name tree (reference 4).
        let mut cleanup = mld.clone().mark_dead();
        let mut taken = Vec::<TestMonitor>::new();
        cleanup.monitors_foreach_delete_yielding(
            &mut MonLnkListYieldState::default(),
            1,
            |monitor| {
                taken.push(monitor);
                1
            },
        );
        cleanup.name_monitors_foreach_delete_yielding(&mut None, 1, |monitor| {
            taken.push(monitor);
            1
        });
        let references = taken
            .iter()
            .map(|half| half.view().reference())
            .collect::<Vec<_>>();
        assert_eq!(references, [3, 4]);
        assert!(!mld.is_alive());
        assert!(mld.monitor_delete_other(&targets[0]).is_none());
        let (origin, _target) = TestMonitor::create(
            node_type::MONITOR_DIST_PROC,
            MonitorReference::ordinary(InlineReference::ordinary(5).term()),
            Term::NIL,
            pid(11),
            Term::NIL,
            None,
        );
        assert!(mld.monitor_insert(origin).is_err());
        drop(taken);
    }

    #[test]
    fn dist_monitor_cleanup_resumes_both_intrusive_trees() {
        use similar_asserts::assert_eq;
        start_test_allocators();
        let dist = std::sync::Arc::new(MonLnkDist::with_connection(42, 7));
        let mut live_halves = Vec::<TestMonitor>::new();
        for id in 1..=3 {
            let reference = MonitorReference::ordinary(InlineReference::ordinary(id).term());
            let (origin, target) = TestMonitor::create(
                node_type::MONITOR_DIST_PROC,
                reference,
                Term::NIL,
                pid(11),
                Term::atom(arinsal_term::atoms::UNDEFINED),
                None,
            );
            assert!(dist.monitor_insert(origin).is_ok());
            live_halves.push(target);
            let (origin, target) = TestMonitor::create(
                node_type::MONITOR_DIST_PROC,
                reference,
                pid(11),
                Term::atom(arinsal_term::atoms::PENDING),
                Term::NIL,
                None,
            );
            dist.with_pend_spawn_exit(|tree| tree.insert(target))
                .unwrap();
            live_halves.push(origin);
        }
        let mut cleanup = dist.mark_dead();
        let mut cursor = None;
        let mut seen = Vec::new();
        for (visited, remaining) in [(1, 0), (2, 0), (3, 1)] {
            assert_eq!(
                cleanup.name_monitors_foreach_delete_yielding(
                    &mut cursor,
                    40,
                    |half: TestMonitor| {
                        seen.push(half.view().reference());
                        40
                    }
                ),
                remaining
            );
            assert_eq!(seen.len(), visited);
        }
        assert!(cursor.is_none());
        assert_eq!(seen, [1, 3, 2]);
        seen.clear();
        for (visited, remaining) in [(1, 0), (2, 0), (3, 1)] {
            assert_eq!(
                cleanup.pend_spawn_exit_foreach_delete_yielding(
                    &mut cursor,
                    1,
                    |half: TestMonitor| {
                        seen.push(half.view().reference());
                        1
                    }
                ),
                remaining
            );
            assert_eq!(seen.len(), visited);
        }
        assert!(cursor.is_none());
        assert_eq!(seen, [1, 3, 2]);
    }

    #[test]
    fn monitor_node_down_removes_the_origin_for_its_connection() {
        use similar_asserts::assert_eq;
        start_test_allocators();
        let node = Term::atom(arinsal_term::Atom(42));
        let mut origins = MonLnkTree::<TestMonitor>::default();
        let first = std::sync::Arc::new(MonLnkDist::with_connection(42, 1));
        let second = std::sync::Arc::new(MonLnkDist::with_connection(42, 2));
        let third = std::sync::Arc::new(MonLnkDist::with_connection(42, 3));
        let take_target = |dist: std::sync::Arc<MonLnkDist>| {
            let mut target = None;
            dist.mark_dead().monitors_foreach_delete_yielding(
                &mut MonLnkListYieldState::default(),
                40,
                |monitor: TestMonitor| {
                    assert!(target.replace(monitor).is_none());
                    40
                },
            );
            target.unwrap()
        };
        origins.monitor_node(pid(11), node, &first);
        origins.monitor_node(pid(11), node, &first);
        let first_target = take_target(first);
        origins.monitor_node(pid(11), node, &second);
        let (first_origin, cost) = origins.remove_node_monitor_down(&first_target);
        assert_eq!(cost, 4);
        assert_eq!(first_origin.view().node_monitor_count(), 2);
        TestMonitor::release_both(first_origin, first_target);
        assert_eq!(origins.get(node).unwrap().dist().connection_id, 2);

        let second_target = take_target(second);
        origins.monitor_node(pid(11), node, &third);
        origins.demonitor_node(node);
        assert_eq!(origins.get(node).unwrap().dist().connection_id, 2);
        let (second_origin, cost) = origins.remove_node_monitor_down(&second_target);
        assert_eq!(cost, 1);
        assert_eq!(second_origin.view().node_monitor_count(), 1);
        TestMonitor::release_both(second_origin, second_target);
        assert!(origins.is_empty());
    }

    #[test]
    fn monitor_halves_share_one_allocation_and_free_with_the_last() {
        start_test_allocators();
        let (origin, target) = TestMonitor::create(
            node_type::MONITOR_PROC,
            MonitorReference::ordinary(InlineReference::ordinary(77).term()),
            pid(1),
            pid(2),
            Term::NIL,
            Term::small(9),
        );
        assert!(origin.is_other_half_of(&target));
        assert_eq!(origin.view().other(), pid(2));
        assert_eq!(target.view().other(), pid(1));
        assert!(target.view().is_target());
        assert_eq!(target.view().tag(), Term::small(9));
        assert!(matches!(
            origin.view().origin_state(),
            Some(OriginMonitor::Process(_))
        ));
        assert!(target.view().origin_state().is_none());
        assert_eq!(origin.view().reference(), 77);
        drop(origin);
        assert_eq!(target.view().tag(), Term::small(9));
        drop(target);
    }

    #[test]
    fn monitor_tree_and_list_hold_the_two_halves() {
        start_test_allocators();
        let mut origins = MonLnkTree::<TestMonitor>::default();
        let mut targets = MonitorList::<u32, u32>::default();
        let mut sent = Vec::new();
        for reference in 0..64u64 {
            let (origin, target) = TestMonitor::create(
                node_type::MONITOR_PROC,
                MonitorReference::ordinary(
                    InlineReference::ordinary(unique::ordinary_ref_key([reference as u32, 1, 0]))
                        .term(),
                ),
                pid(1),
                pid(2),
                Term::NIL,
                Term::small(reference as i64),
            );
            origins.insert(origin);
            targets.insert(target);
            sent.push(unique::ordinary_ref_key([reference as u32, 1, 0]));
        }
        check_tree(&origins);
        assert_eq!(targets.iter().count(), 64);
        for (index, reference) in sent.iter().enumerate() {
            let mut origin = origins
                .remove(InlineReference::ordinary(*reference).term())
                .expect("origin half");
            origin.add_flags(node_flag::PRIO_ML);
            let target = targets.remove_target_of(&origin).expect("target half");
            assert!(target.is_other_half_of(&origin));
            assert_eq!(target.view().tag(), Term::small(index as i64));
            assert!(origin.view().prio_ml());
            assert!(!target.view().prio_ml());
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
        start_test_allocators();
        let (origin, target) = TestMonitor::create(
            node_type::MONITOR_DIST_PROC,
            MonitorReference::ordinary(InlineReference::ordinary(5).term()),
            pid(1),
            pid(2),
            Term::NIL,
            Term::small(7),
        );
        let signal = MonitorData::half_signal::<Half>(target);
        similar_asserts::assert_eq!(sigtag::ty(signal.tag()), node_type::MONITOR_DIST_PROC);
        let target = MonitorData::take_signal_half(signal);
        assert!(target.is_other_half_of(&origin));
        let signal = MonitorData::half_signal::<Half>(origin);
        similar_asserts::assert_eq!(sigtag::ty(signal.tag()), node_type::MONITOR_DIST_PROC);
        let origin = MonitorData::take_signal_half(signal);
        similar_asserts::assert_eq!(origin.view().reference(), 5);
        drop(target);
        assert_eq!(origin.view().tag(), Term::small(7));
    }

    #[test]
    fn a_target_is_removed_from_its_process_list() {
        start_test_allocators();
        let mut first = MonitorList::<u32, u32>::default();
        let second = MonitorList::<u32, u32>::default();
        let (origin, target) = TestMonitor::create(
            node_type::MONITOR_PROC,
            MonitorReference::ordinary(InlineReference::ordinary(1).term()),
            pid(1),
            pid(2),
            Term::NIL,
            None,
        );
        first.insert(target);
        assert!(first.remove_target_of(&origin).is_some());
        assert!(second.is_empty());
        drop(origin);
    }

    #[test]
    fn reference_order_is_memcmp_of_the_reference_words() {
        let low = InlineReference::ordinary(unique::ordinary_ref_key([0x0100, 0, 0]));
        let high = InlineReference::ordinary(unique::ordinary_ref_key([0x0001, 0, 0]));
        // Little-endian memcmp: the low byte of the first word decides first.
        assert_eq!(
            ReferenceOrder::compare(low.term(), high.term()),
            Ordering::Less
        );
    }

    #[test]
    fn monitor_tree_distinguishes_pid_marker_from_ordinary_reference() {
        start_test_allocators();
        let mut heap = arinsal_term::VecHeap::new();
        let numbers = [42, 0x9000_0008, 0xf5b4];
        let ordinary = Term::local_ref(&mut heap, numbers);
        let alias = Term::local_pid_ref(&mut heap, numbers, pid(1)).expect("PID reference");
        let (origin, _target) = TestMonitor::create(
            node_type::MONITOR_PROC,
            MonitorReference::pid_ref(alias),
            pid(1),
            pid(2),
            Term::NIL,
            None,
        );
        let mut monitors = MonLnkTree::default();
        monitors.insert(origin);
        assert!(monitors.get(ordinary).is_none());
        assert!(monitors.get(alias).is_some());
    }
}
