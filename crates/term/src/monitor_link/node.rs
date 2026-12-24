//! The node of a monitor half or link: node types and flags, the tree and list links a node
//! overlays with a queued signal header, and the handle trait of the owners of nodes.
//!
//! Port of erts/emulator/beam/erl_monitor_link.h (`ErtsMonLnkNode`, `ERTS_ML_*` flags and
//! types), OTP-29.1.1.

use super::{KeyOrder, Link, Monitor, MonitorDataPart, raw};
use arinsal_term::Term;
use std::cell::Cell;
use std::marker::PhantomData;
use std::mem::ManuallyDrop;
use std::ptr::NonNull;

pub(super) type NodePtr = NonNull<MonLnkNode>;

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
    /// `ERTS_ML_FLG_DBG_VISITED`: set by the `node_and_dist_references` walk, in the most
    /// significant bit.
    pub const DBG_VISITED: u32 = 1 << (BASE + 24);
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
pub(super) const RED: usize = 1;

/// Tree links (`ErtsMonLnkTreeNode`): parent pointer and colour, right, left.
#[repr(C)]
#[derive(Clone, Copy)]
pub(super) struct TreeLinks {
    pub(super) parent: usize,
    pub(super) right: Option<NodePtr>,
    pub(super) left: Option<NodePtr>,
}

/// List links (`ErtsMonLnkListNode`).
#[repr(C)]
#[derive(Clone, Copy)]
pub(super) struct ListLinks {
    pub(super) next: Option<NodePtr>,
    pub(super) prev: Option<NodePtr>,
}

/// The container links of a node: a node is in at most one tree or list at a time, or queued
/// as a signal, when the signal header overlays them (`ErtsMonLnkNode.node.signal`).
#[repr(C)]
pub(super) union NodeLinks {
    _signal: std::mem::MaybeUninit<
        [usize; arinsal_term::message::NODE_HEADER_BYTES / std::mem::size_of::<usize>()],
    >,
    pub(super) tree: TreeLinks,
    pub(super) list: ListLinks,
}

/// One monitor half or link (`ErtsMonLnkNode`).
#[repr(C)]
pub struct MonLnkNode {
    pub(super) node: NodeLinks,
    /// `other.item`: the far end as an `Eterm` word (internal pid or port, boxed external pid,
    /// node name atom, ...), or the immediate reason of a queued monitor-down signal.
    pub(super) other: MonitorOther,
    /// Offset from the start of the containing structure to this node.
    pub(super) offset: u16,
    /// Offset from this node to its key.
    pub(super) key_offset: u16,
    pub(super) flags: u32,
}

#[repr(C)]
pub(super) union MonitorOther {
    pub(super) item: Term,
    pub(super) ptr: ManuallyDrop<Cell<*mut ()>>,
}

impl MonLnkNode {
    // Port of erts/emulator/beam/erl_monitor_link.c (erts_monitor_create,
    // erts_link_internal_create, erts_link_external_create), OTP-29.1.1.
    pub(super) fn new(other: MonitorOther, offset: usize, key_offset: usize, flags: u32) -> Self {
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
    pub(super) node: NodePtr,
    pub(super) _handle: PhantomData<H>,
}

mod sealed {
    pub trait NodeHandle {}

    impl<I: super::MonitorDataPart, O: super::MonitorDataPart, S> NodeHandle
        for super::Monitor<I, O, S>
    {
    }
    impl NodeHandle for super::Link {}
}

pub(super) fn node_other(node: NodePtr) -> Term {
    raw::other_item(node)
}
