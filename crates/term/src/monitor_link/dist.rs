//! The monitors and links of one distribution connection (`ErtsMonLnkDist`) and the cleanup
//! of an entry when its connection goes down.
//!
//! Port of erts/emulator/beam/erl_monitor_link.h and erl_monitor_link.c (`ErtsMonLnkDist`,
//! `erts_monitor_dist_*`, `erts_link_dist_*`), OTP-29.1.1.

use super::raw::{node_flags, set_node_flags};
use super::{
    ContainedNode, Link, LinkRef, MonLnkDistPtr, MonLnkListYieldState, MonLnkTree,
    MonLnkTreeYieldState, Monitor, MonitorData, MonitorDataPart, MonitorRef, NodeHandle, NodePtr,
    dl_list_delete, dl_list_insert, first_postorder, list_foreach, list_foreach_delete_yielding,
    next_postorder, node_flag, raw, tree_foreach_delete_yielding,
};
use arinsal_term::Term;
use std::cell::UnsafeCell;
use std::marker::PhantomData;

/// Distribution state attached to an external link or monitor (`ErtsMonLnkDist`): the
/// connection the dist half was inserted in, or the dead-dist record of a link made while the
/// node was not alive or not connected.
// Port of erts/emulator/beam/erl_monitor_link.h (ErtsMonLnkDist), OTP-29.1.1.
#[repr(C)]
pub struct MonLnkDist {
    pub(super) nodename: Term,
    /// `connection_id`; `!0` until a connection sets it.
    pub connection_id: u32,
    pub(super) refc: std::sync::atomic::AtomicIsize,
    pub(super) mtx: arinsal_alloc::ethread::ErtsMtx,
    pub(super) alive: UnsafeCell<i32>,
    pub(super) roots: raw::MonLnkDistRoots,
    pub(super) cleanup_lop: UnsafeCell<arinsal_thr_progress::ErtsThrPrgrLaterOp>,
}

/// The roots of `ErtsMonLnkDist`, accessed under `mtx` until cleanup takes ownership.
#[derive(Default)]
#[repr(C)]
pub(super) struct MonLnkDistRoots {
    /// `links`: a circular list of dist halves, each owning one reference to its `ELink`.
    pub(super) links: Option<NodePtr>,
    /// `monitors`: a circular list of monitor halves held by the connection, each owning one
    /// reference to its `MonitorData`.
    pub(super) monitors: Option<NodePtr>,
    /// `orig_name_monitors`: the origin halves of monitors by name, a tree keyed by reference.
    pub(super) orig_name_monitors: Option<NodePtr>,
    /// `dist_pend_spawn_exit`: target halves of the pending-spawn monitors of exiting parents,
    /// and records of spawn results that reached no parent, a tree keyed by reference.
    pub(super) dist_pend_spawn_exit: Option<NodePtr>,
}

/// The detached `ErtsMonLnkDist` reference owned by the connection cleanup callback.
pub struct MonLnkDistCleanup(pub(super) MonLnkDistPtr);

impl std::fmt::Debug for MonLnkDist {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MonLnkDist")
            .field("nodename", &self.nodename())
            .field("connection_id", &self.connection_id)
            .finish_non_exhaustive()
    }
}

impl MonLnkDist {
    /// Atom index of `mld->nodename`.
    pub fn nodename(&self) -> u32 {
        self.nodename.as_atom().expect("distribution node atom").0
    }

    /// `mld->alive` (`ErtsMonLnkDist.alive` in erl_monitor_link.h).
    pub fn is_alive(&self) -> bool {
        self.lock().is_alive()
    }

    pub(super) fn lock(&self) -> raw::MonLnkDistGuard<'_> {
        raw::MonLnkDistGuard::lock(self)
    }
}

impl MonLnkDistPtr {
    /// Close the detached connection to further monitor and link insertions.
    // Port of erts/emulator/beam/dist.c (schedule_con_monitor_link_seq_cleanup), OTP-29.1.1.
    pub fn mark_dead(self) -> MonLnkDistCleanup {
        self.lock().mark_dead();
        MonLnkDistCleanup(self)
    }

    /// Port of erts/emulator/beam/erl_monitor_link.h (erts_monitor_dist_insert), OTP-29.1.1:
    /// put a monitor half into the connection unless it is dead, in which case the half comes
    /// back. An origin half by name goes into `orig_name_monitors`, any other into `monitors`.
    pub fn monitor_insert<I: MonitorDataPart, O: MonitorDataPart, S>(
        self,
        monitor: Monitor<I, O, S>,
    ) -> Result<(), Monitor<I, O, S>> {
        let alive = self.lock();
        if !alive.is_alive() {
            return Err(monitor);
        }
        monitor.set_dist(self);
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
}

impl MonLnkDist {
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
        if !alive.is_alive() {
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
        if !alive.is_alive() {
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
        if !alive.is_alive() {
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
    /// `erts_monitor_list_foreach(mld->monitors, ...)` then
    /// `erts_monitor_tree_foreach(mld->orig_name_monitors, ...)`, not deleting, read without
    /// `mtx` as dist.c print_monitor_info does.
    ///
    /// Contract: the caller has every other managed thread blocked: the crash dump
    /// (erts_thr_progress_fatal_error_block) or `system_info(dist)` (erts_thr_progress_block).
    // Port of erts/emulator/beam/erl_monitor_link.c (erts_monitor_list_foreach,
    // erts_monitor_tree_foreach), OTP-29.1.1, for dist.c print_monitor_info.
    pub fn monitors_foreach<I: MonitorDataPart, O: MonitorDataPart, S>(
        &self,
        mut f: impl FnMut(MonitorRef<'_, I, O, S>),
    ) {
        let roots = self.roots.unlocked();
        list_foreach(roots.monitors, |node| {
            f(MonitorRef {
                node,
                _monitor: PhantomData,
            })
        });
        let mut node = roots.orig_name_monitors.map(first_postorder);
        while let Some(current) = node {
            node = next_postorder(current);
            f(MonitorRef {
                node: current,
                _monitor: PhantomData,
            });
        }
    }

    /// `erts_link_list_foreach(mld->links, ...)`, not deleting, read without `mtx` as dist.c
    /// print_link_info does (contract of [`Self::monitors_foreach`]).
    // Port of erts/emulator/beam/erl_monitor_link.c (erts_link_list_foreach), OTP-29.1.1, for
    // dist.c print_link_info.
    pub fn links_foreach(&self, mut f: impl FnMut(LinkRef<'_>)) {
        list_foreach(self.roots.unlocked().links, |node| {
            f(LinkRef {
                node,
                _link: PhantomData,
            })
        });
    }
}

/// The monitors and links of a connection while its `mtx` is held.
pub struct MonLnkDistLocked<'a> {
    dist: &'a MonLnkDist,
    alive: raw::MonLnkDistGuard<'a>,
}

impl MonLnkDist {
    /// `erts_mtx_lock(&mld->mtx)` around a walk; `None` once the connection is dead, whose lists
    /// belong to its cleanup.
    pub fn locked(&self) -> Option<MonLnkDistLocked<'_>> {
        let alive = self.lock();
        alive
            .is_alive()
            .then_some(MonLnkDistLocked { dist: self, alive })
    }
}

impl MonLnkDistLocked<'_> {
    /// `orig_name_monitors`, then `monitors`.
    // Port of erts/emulator/beam/erl_bif_info.c (erts_debug_get_internal_state_1,
    // {monitor_list, Node}), OTP-29.1.1.
    pub fn monitors_foreach<I: MonitorDataPart, O: MonitorDataPart, S>(
        &self,
        mut f: impl FnMut(MonitorRef<'_, I, O, S>),
    ) {
        let mut each = |node| {
            f(MonitorRef {
                node,
                _monitor: PhantomData,
            })
        };
        self.dist.roots.with_live(&self.alive, |roots| {
            let mut node = roots.orig_name_monitors.map(first_postorder);
            while let Some(current) = node {
                node = next_postorder(current);
                each(current);
            }
            list_foreach(roots.monitors, each);
        });
    }

    /// `erts_link_list_foreach(mld->links, ...)`.
    // Port of erts/emulator/beam/erl_bif_info.c (erts_debug_get_internal_state_1,
    // {link_list, Node}), OTP-29.1.1.
    pub fn links_foreach(&self, mut f: impl FnMut(LinkRef<'_>)) {
        self.dist.roots.with_live(&self.alive, |roots| {
            list_foreach(roots.links, |node| {
                f(LinkRef {
                    node,
                    _link: PhantomData,
                })
            });
        });
    }
}

impl MonLnkDistCleanup {
    /// Release the detached entry's reference after draining the four roots.
    // Port of erts/emulator/beam/dist.c (con_monitor_link_seq_cleanup), OTP-29.1.1.
    pub fn release(self) {
        self.0.dec_refc();
    }

    /// Walk `mld->links` after the connection marked `mld` dead.
    // Port of erts/emulator/beam/erl_monitor_link.c (erts_link_list_foreach_delete_yielding).
    pub fn links_foreach_delete_yielding(
        &mut self,
        cursor: &mut MonLnkListYieldState,
        reds: isize,
        f: impl FnMut(Link, isize) -> isize,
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
        f: impl FnMut(Monitor<I, O, S>, isize) -> isize,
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
        mut f: impl FnMut(Monitor<I, O, S>, isize) -> isize,
    ) -> isize {
        raw::with_dead_roots(self, |roots| {
            tree_foreach_delete_yielding(
                &mut roots.orig_name_monitors,
                |root| root,
                cursor,
                reds,
                |handle, _, reds| f(handle, reds),
            )
        })
    }

    /// Walk `mld->dist_pend_spawn_exit` in the tree's delete order.
    // Port of erts/emulator/beam/dist.c (con_monitor_link_seq_cleanup), OTP-29.1.1.
    pub fn pend_spawn_exit_foreach_delete_yielding<I: MonitorDataPart, O: MonitorDataPart, S>(
        &mut self,
        cursor: &mut Option<MonLnkTreeYieldState<Monitor<I, O, S>>>,
        reds: isize,
        mut f: impl FnMut(Monitor<I, O, S>, isize) -> isize,
    ) -> isize {
        raw::with_dead_roots(self, |roots| {
            tree_foreach_delete_yielding(
                &mut roots.dist_pend_spawn_exit,
                |root| root,
                cursor,
                reds,
                |handle, _, reds| f(handle, reds),
            )
        })
    }
}
