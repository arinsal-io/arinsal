//! Doubly linked circular lists of nodes: the target monitor list of a process and the list
//! operations the distribution entry and the monitor subtables share.
//!
//! Port of erts/emulator/beam/erl_monitor_link.h and erl_monitor_link.c (`erts_monitor_list_*`,
//! `erts_ml_dl_list_*`), OTP-29.1.1.

use super::raw::{list_links, node_flags, set_node_flags};
use super::{
    ContainedNode, MonLnkListYieldState, Monitor, MonitorDataPart, MonitorRef, NodeHandle, NodePtr,
    node_flag, raw,
};
use std::marker::PhantomData;

/// A doubly linked circular list of monitor target halves (`ERTS_P_LT_MONITORS`): the one
/// list pointer erts keeps in the process struct.
#[repr(transparent)]
pub struct MonitorList<I: MonitorDataPart, O: MonitorDataPart, S = ()> {
    pub(super) first: Option<NodePtr>,
    pub(super) _handles: PhantomData<Monitor<I, O, S>>,
}

impl<I: MonitorDataPart, O: MonitorDataPart, S> Default for MonitorList<I, O, S> {
    fn default() -> Self {
        Self::new()
    }
}

impl<I: MonitorDataPart, O: MonitorDataPart, S> Drop for MonitorList<I, O, S> {
    fn drop(&mut self) {
        for handle in self.drain() {
            drop(handle);
        }
    }
}

impl<I: MonitorDataPart, O: MonitorDataPart, S> MonitorList<I, O, S> {
    /// An empty monitor list (`NULL`).
    pub const fn new() -> Self {
        Self {
            first: None,
            _handles: PhantomData,
        }
    }

    /// The list head is `NULL` (`ErtsMonitor *list` in erl_monitor_link.h).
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
                raw::set_list_prev(first, ml);
                raw::set_list_next(last, ml);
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
            raw::set_list_next(prev, next);
            raw::set_list_prev(next, prev);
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

    /// `erts_monitor_list_foreach_delete_yielding`: delete from the list on `reds`, at least
    /// one node a call. The list keeps its first node until the walk ends. Returns 0 to
    /// yield, with the next node in `yspp`.
    // Port of erts/emulator/beam/erl_monitor_link.c (erts_monitor_list_foreach_delete_yielding),
    // OTP-29.1.1.
    pub fn foreach_delete_yielding(
        &mut self,
        yspp: &mut MonLnkListYieldState,
        reds: isize,
        f: impl FnMut(Monitor<I, O, S>, isize) -> isize,
    ) -> isize {
        list_foreach_delete_yielding(&mut self.first, yspp, reds, f)
    }

    /// `erts_debug_monitor_list_destroying_foreach`: the halves a destroying walk that
    /// yielded with `yspp` has not reached; the whole list when it has not started.
    // Port of erts/emulator/beam/erl_monitor_link.c
    // (erts_debug_monitor_list_destroying_foreach), OTP-29.1.1.
    pub fn debug_destroying_foreach(
        &self,
        yspp: &MonLnkListYieldState,
        mut f: impl FnMut(MonitorRef<'_, I, O, S>),
    ) {
        let Some(first) = self.first else { return };
        let mut node = yspp.0.unwrap_or(first);
        loop {
            // The nodes before the cursor are gone: `first` is only compared with.
            let next = list_links(node).next.expect("circular list");
            f(MonitorRef {
                node,
                _monitor: PhantomData,
            });
            if next == first {
                break;
            }
            node = next;
        }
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

// Port of erts/emulator/beam/erl_monitor_link.c (ml_dl_list_foreach_yielding with no limit),
// OTP-29.1.1.
pub(super) fn list_foreach(list: Option<NodePtr>, mut f: impl FnMut(NodePtr)) {
    if let Some(first) = list {
        let mut node = first;
        loop {
            let next = list_links(node).next.expect("circular list");
            f(node);
            if next == first {
                break;
            }
            node = next;
        }
    }
}

// Port of erts/emulator/beam/erl_monitor_link.c (ml_dl_list_foreach_delete_yielding), OTP-29.1.1.
pub(super) fn list_foreach_delete_yielding<H: NodeHandle>(
    list: &mut Option<NodePtr>,
    cursor: &mut MonLnkListYieldState,
    mut reds: isize,
    mut f: impl FnMut(H, isize) -> isize,
) -> isize {
    if let Some(first) = *list {
        let mut node = cursor.0.unwrap_or(first);
        loop {
            let next = list_links(node).next.expect("circular list");
            set_node_flags(node, node_flags(node) & !node_flag::IN_TABLE);
            let handle = H::from_node(ContainedNode {
                node,
                _handle: PhantomData,
            });
            reds -= f(handle, reds);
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

/// `erts_ml_dl_list_insert__`: append `node` before the first node of a circular list.
pub(super) fn dl_list_insert(first: &mut Option<NodePtr>, node: NodePtr) {
    match *first {
        None => {
            raw::init_list_links(node, node, node);
            *first = Some(node);
        }
        Some(head) => {
            let last = list_links(head).prev.expect("circular list");
            raw::init_list_links(node, head, last);
            raw::set_list_prev(head, node);
            raw::set_list_next(last, node);
        }
    }
}

/// `erts_ml_dl_list_delete__`.
pub(super) fn dl_list_delete(first: &mut Option<NodePtr>, node: NodePtr) {
    let links = list_links(node);
    let next = links.next.expect("circular list");
    if next == node {
        *first = None;
    } else {
        let prev = links.prev.expect("circular list");
        if *first == Some(node) {
            *first = Some(next);
        }
        raw::set_list_next(prev, next);
        raw::set_list_prev(next, prev);
    }
}
