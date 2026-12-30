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
//!
//! The modules, by subject: `node` (the node and its flags), `key_order` (key comparison),
//! `tree` and `list` (the containers), `monitor_data` and `monitor_origin` (the monitor
//! allocation and its origin state), `signal` (halves in transit), `monitor` and `link` (the
//! handles and their per-process tree operations), `dist` (the per-connection state), `raw`
//! (all raw-pointer access).

#[allow(unsafe_code)]
pub mod raw;
pub use raw::queued_monitor_origin;
use raw::{node_flags, node_to_main};

mod dist;
mod key_order;
mod link;
mod list;
mod monitor;
mod monitor_data;
mod monitor_origin;
mod node;
mod signal;
mod tree;

use dist::MonLnkDistRoots;
pub use dist::{MonLnkDist, MonLnkDistCleanup, MonLnkDistLocked};
pub use key_order::{KeyOrder, PidOrder, ReferenceOrder};
use link::{ELink, ILink, elink_of};
pub use link::{Link, LinkMut, LinkRef};
pub use list::{ListDrain, MonitorList};
use list::{dl_list_delete, dl_list_insert, list_foreach, list_foreach_delete_yielding};
pub use monitor::{Monitor, MonitorMut, MonitorRef};
pub use monitor_data::{
    InlineReference, MonitorData, MonitorDataExtended, MonitorDataHeap, MonitorDataPart,
    MonitorDataTagged, MonitorInfo, MonitorSuspend,
};
use monitor_data::{MonitorExtendedData, MonitorExtendedPointer};
pub use monitor_origin::{DistOrigin, OriginHalf, OriginMonitor};
pub use node::{ContainedNode, MonLnkNode, NodeHandle, node_flag, node_type};
use node::{ListLinks, MonitorOther, NodeLinks, NodePtr, RED, TreeLinks, node_other};
pub use signal::{HalfSignal, UnlinkOp};
use signal::{UNLINK_OP_WORDS, UnlinkOpData};
pub use tree::{MonLnkTree, TreeDrain};
use tree::{TreeDeleteYieldState, first_postorder, next_postorder, tree_foreach_delete_yielding};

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

/// Initialize the experimental scheduler-preferred pool for plain port monitors.
pub use raw::init_port_monitor_pool;

pub use raw::{
    ErtsScheduleThrPrgrLaterCleanupOpFn, MonLnkDistPtr, MonLnkListYieldState, MonLnkTreeYieldState,
};
