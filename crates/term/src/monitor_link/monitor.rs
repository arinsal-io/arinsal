//! Monitor halves: the owned handle, the borrowed views and the per-process monitor tree
//! operations (node and suspend monitors, aliases, demonitor).
//!
//! Port of erts/emulator/beam/erl_monitor_link.h and erl_monitor_link.c (`ErtsMonitor`,
//! `erts_monitor_*`), OTP-29.1.1.

use super::raw::{list_links, node_flags, node_key, node_to_main, set_node_flags};
use super::{
    ContainedNode, MonLnkDistPtr, MonLnkTree, MonLnkTreeYieldState, MonitorData,
    MonitorDataExtended, MonitorDataHeap, MonitorDataPart, MonitorOther, MonitorSuspend,
    NodeHandle, NodePtr, OriginHalf, OriginMonitor, ProcessSuspendMonitor, ReferenceOrder,
    dl_list_delete, dl_list_insert, node_flag, node_other, node_type, raw,
};
use arinsal_erts_process::unique;
use arinsal_term::Term;
use std::marker::PhantomData;
use std::ptr::NonNull;
use std::sync::atomic::Ordering as AtomicOrdering;

/// One half of a monitor, owned by the process that holds it (`ErtsMonitor`).
pub struct Monitor<I: MonitorDataPart, O: MonitorDataPart, S = ()> {
    pub(super) node: NodePtr,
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
        reference: Term,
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
        let (origin, target) = Self::create_with_origin(
            kind,
            ref_term,
            MonitorOther { item: origin },
            target,
            name,
            tag,
        );
        if add_oflags != 0 {
            set_node_flags(origin.node, node_flags(origin.node) | add_oflags);
        }
        (origin, target)
    }

    #[inline]
    pub(super) fn create_with_origin(
        kind: u32,
        reference: Term,
        origin: MonitorOther,
        target: Term,
        name: Term,
        tag: Option<Term>,
    ) -> (Self, Self) {
        debug_assert!(kind < node_type::MONITOR_ALIAS);
        let (origin, target) = raw::create_monitor::<I, O, S>(
            kind,
            reference,
            origin,
            target,
            name,
            tag.unwrap_or(Term::NON_VALUE),
        );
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

    /// Attach the connection to an extended monitor.
    // Port of erts/emulator/beam/erl_monitor_link.h (erts_monitor_dist_insert) and
    // dist.c (dist_pend_spawn_exit_save_child_result), OTP-29.1.1.
    pub fn set_dist(&self, dist: MonLnkDistPtr) {
        debug_assert!(node_flags(self.node) & node_flag::EXTENDED != 0);
        raw::set_monitor_dist::<I, O, S>(self.node, dist);
        dist.inc_refc();
    }

    /// Transfer the initial reference of a dead distribution record to this monitor.
    // Port of erts/emulator/beam/erl_monitor_link.c (erts_monitor_set_dead_dist), OTP-29.1.1.
    pub fn set_dead_dist(&self, nodename: u32) {
        debug_assert_eq!(
            node_flags(self.node) & node_flag::TYPE_MASK,
            node_type::MONITOR_DIST_PROC
        );
        raw::set_monitor_dist::<I, O, S>(self.node, MonLnkDistPtr::dead(nodename));
    }

    /// `erts_monitor_create(ERTS_MON_TYPE_ALIAS, ref, creator, NIL, NIL, THE_NON_VALUE)`
    /// followed by `amdp->origin.flags |= add_oflags` (the `ERTS_ML_STATE_ALIAS_*` state and
    /// `ERTS_ML_FLG_PRIO_ALIAS`).
    // Port of erts/emulator/beam/erl_monitor_link.c (erts_monitor_create, ERTS_MON_TYPE_ALIAS)
    // and bif.c (alias_1), OTP-29.1.1.
    pub fn create_alias(reference: Term, add_oflags: u32, creator: Term) -> Self {
        debug_assert_eq!(add_oflags & node_flag::RESERVED, 0);
        let (node, _) = raw::create_monitor::<I, O, S>(
            node_type::MONITOR_ALIAS,
            reference,
            MonitorOther { item: creator },
            Term::NIL,
            Term::NIL,
            Term::NON_VALUE,
        );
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

    pub(super) fn target_node(&self) -> NodePtr {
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

    /// The monitor data both halves are part of.
    // Port of erts/emulator/beam/erl_monitor_link.h (erts_monitor_to_data), OTP-29.1.1.
    pub fn to_data(&self) -> NonNull<u8> {
        node_to_main(self.node)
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
        std::mem::forget(target);
        raw::release_monitor::<I, O, S>(origin, 2);
    }
}

/// A borrowed monitor half.
pub struct MonitorRef<'a, I: MonitorDataPart, O: MonitorDataPart, S = ()> {
    pub(super) node: NodePtr,
    pub(super) _monitor: PhantomData<&'a Monitor<I, O, S>>,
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

    /// `erts_monitor_size(mon)`: this half's share of the monitor block. Like erts it leaves out
    /// a saved tag and the words reserved for a pending spawn's pid.
    // Port of erts/emulator/beam/erl_monitor_link.c:1205 (erts_monitor_size), OTP-29.1.1.
    pub fn size(self) -> usize {
        let data = MonitorData::<I, O, S>::from_node(self.node);
        let size = match self.kind() {
            node_type::MONITOR_ALIAS => size_of::<MonitorData<I, O, S>>(),
            node_type::MONITOR_SUSPEND => size_of::<MonitorSuspend<I, O, S>>(),
            _ if self.flags() & node_flag::EXTENDED == 0 => size_of::<MonitorDataHeap<I, O, S>>(),
            kind => {
                let mut words = arinsal_term::size_object(data.reference);
                if matches!(
                    kind,
                    node_type::MONITOR_DIST_PROC | node_type::MONITOR_DIST_PORT
                ) {
                    words += arinsal_term::size_object(node_other(raw::origin_node(data)))
                        + arinsal_term::size_object(node_other(raw::target_node(data)));
                }
                size_of::<MonitorDataExtended<I, O, S>>() + words * size_of::<u64>()
            }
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

    pub fn spawn_pending(self) -> bool {
        node_flags(self.node) & node_flag::SPAWN_PENDING != 0
    }

    /// The terms an extended monitor keeps off any process heap: the reference, both far ends
    /// and a saved tag. Empty for a monitor that is not extended and for a node monitor.
    // Port of erts/emulator/beam/erl_node_tables.c (insert_monitor_data), OTP-29.1.1.
    pub fn offheap_terms(self) -> smallvec::SmallVec<[Term; 4]> {
        let mut terms = smallvec::SmallVec::new();
        if node_flags(self.node) & node_flag::EXTENDED == 0
            || self.kind() == node_type::MONITOR_NODE
        {
            return terms;
        }
        let data = MonitorData::<I, O, S>::from_node(self.node);
        terms.push(self.reference_term());
        // A resource target half holds a pointer, not a term.
        if !matches!(
            self.kind(),
            node_type::MONITOR_RESOURCE | node_type::MONITOR_ALIAS
        ) {
            terms.push(node_other(raw::origin_node(data)));
            terms.push(node_other(raw::target_node(data)));
        }
        terms.extend(self.info().tag());
        if self.info().spawn_pending() {
            terms.extend(self.info().reply_tag());
        }
        terms
    }

    /// A monitor half queued as a signal in an intrusive queue, whose header overlays its tree
    /// links (`(ErtsMonitor *) sig`).
    ///
    /// Contract: `header` is the node of a queued signal whose tag has the host bit, written by
    /// `into_signal_header` of a monitor half of this type, and stays queued for `'a`.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c (erts_proc_sig_debug_foreach_sig),
    // OTP-29.1.1.
    pub fn from_queued_signal(header: NonNull<u8>) -> Self {
        Self {
            node: header.cast(),
            _monitor: PhantomData,
        }
    }

    /// `mdp->origin.flags`, the flags of the origin half of the monitor data this half is part
    /// of.
    // Port of erts/emulator/beam/erl_node_tables.c (insert_monitor_data), OTP-29.1.1.
    pub fn origin_flags(self) -> u32 {
        node_flags(raw::origin_node(MonitorData::<I, O, S>::from_node(
            self.node,
        )))
    }

    /// `mdp->origin.flags |= ERTS_ML_FLG_DBG_VISITED`. The caller blocks thread progress, so no
    /// other thread reads or writes the flags.
    // Port of erts/emulator/beam/erl_node_tables.c (insert_monitor_data), OTP-29.1.1.
    pub fn set_dbg_visited(self) {
        let origin = raw::origin_node(MonitorData::<I, O, S>::from_node(self.node));
        set_node_flags(origin, node_flags(origin) | node_flag::DBG_VISITED);
    }

    /// `mdp->origin.flags &= ~ERTS_ML_FLG_DBG_VISITED`, as above.
    // Port of erts/emulator/beam/erl_node_tables.c (clear_visited_monitor), OTP-29.1.1.
    pub fn clear_dbg_visited(self) {
        let origin = raw::origin_node(MonitorData::<I, O, S>::from_node(self.node));
        set_node_flags(origin, node_flags(origin) & !node_flag::DBG_VISITED);
    }

    /// `mon->flags`.
    pub fn flags(self) -> u32 {
        node_flags(self.node)
    }

    pub fn info(self) -> Self {
        self
    }

    /// The tag term saved in a tagged monitor (`ErtsMonitorDataTagHeap.heap` in
    /// erl_monitor_link.h, `ERTS_ML_FLG_TAG`); `None` for an untagged one.
    pub fn tag(self) -> Option<Term> {
        let flags = self.flags();
        (flags & node_flag::TAG != 0).then(|| raw::monitor_tag::<I, O, S>(self.node, flags).term())
    }

    /// `tag_storage` of a tagged monitor (`ERTS_ML_FLG_TAG`): `&mdep->heap[0]` of an extended
    /// monitor, else `&mdtp->heap[0]` (`ErtsMonitorDataTagHeap`); `save_heap_frag_eterm` moves
    /// the tag out of it into the DOWN message.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c (convert_to_down_message, tag_storage),
    // OTP-29.1.1.
    pub fn tag_storage(self) -> &'a arinsal_term::message::HeapFragmentTerm {
        let flags = self.flags();
        debug_assert!(flags & node_flag::TAG != 0);
        raw::monitor_tag::<I, O, S>(self.node, flags)
    }

    /// `&mdep->u.name` of an extended monitor: the registered name, or the reply tag of a
    /// pending spawn (erl_monitor_link.c erts_monitor_create, `pending_flag`).
    pub fn name_storage(self) -> &'a arinsal_term::message::HeapFragmentTerm {
        debug_assert!(self.flags() & node_flag::EXTENDED != 0);
        raw::monitor_ext_name::<I, O, S>(self.node)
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
        Some(arinsal_term::global_atoms().entry(self.port_name()?).name)
    }

    /// The connection pointer held by this extended monitor.
    pub fn dist(self) -> MonLnkDistPtr {
        raw::monitor_ext::<I, O, S>(self.node)
            .dist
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
    pub fn monitor_node(&mut self, pid: Term, node: Term, dist: MonLnkDistPtr) {
        let create = || {
            Monitor::create(
                node_type::MONITOR_NODE,
                Term::NIL,
                pid,
                node,
                Term::NIL,
                None,
            )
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
                Term::NIL,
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
                Term::NIL,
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

    /// Take the origin of a delivered DOWN out of the tree of its process ([`Self::end_origin`]).
    // Port of erts/emulator/beam/erl_proc_sig_queue.c (erts_proc_sig_handle_incoming,
    // ERTS_SIG_Q_OP_MONITOR_DOWN), OTP-29.1.1.
    pub fn end_down_origin(
        &mut self,
        target: &Monitor<I, O, S>,
        creator: Term,
    ) -> Monitor<I, O, S> {
        let node = target.down_origin().expect("active DOWN origin").node;
        self.end_origin(node, creator)
    }

    /// [`Self::end_down_origin`] for a DOWN that names the monitor by its reference.
    pub fn end_origin_by_ref(
        &mut self,
        reference: Term,
        creator: Term,
    ) -> Option<Monitor<I, O, S>> {
        let node = self.lookup_node(reference)?;
        Some(self.end_origin(node, creator))
    }

    /// Take an origin out of the tree. In the state `ERTS_ML_STATE_ALIAS_UNALIAS` an alias of the
    /// same reference takes its place in the tree, with the state and `ERTS_ML_FLG_PRIO_ALIAS`;
    /// the other states end with the monitor.
    // Port of erts/emulator/beam/bif.c (demonitor) and erl_proc_sig_queue.c
    // (erts_proc_sig_handle_incoming): erts_monitor_tree_replace or erts_monitor_tree_delete.
    #[inline]
    fn end_origin(&mut self, node: NodePtr, creator: Term) -> Monitor<I, O, S> {
        if node_flags(node) & (node_flag::STATE_ALIAS_MASK | node_flag::SPAWN_PENDING)
            == node_flag::STATE_ALIAS_UNALIAS
        {
            return self.replace_by_alias(node, creator);
        }
        self.remove_origin_node(node)
    }

    #[inline(never)]
    fn replace_by_alias(&mut self, node: NodePtr, creator: Term) -> Monitor<I, O, S> {
        let moved = node_flags(node) & (node_flag::STATE_ALIAS_MASK | node_flag::PRIO_ALIAS);
        let alias = Monitor::<I, O, S>::create_alias(node_key(node), moved, creator).into_node();
        raw::init_tree_links(alias);
        self.replace_node(node, alias);
        set_node_flags(alias, node_flags(alias) | node_flag::IN_TABLE);
        set_node_flags(node, node_flags(node) & !(moved | node_flag::IN_TABLE));
        Monitor::from_node(ContainedNode {
            node,
            _handle: PhantomData,
        })
    }

    #[inline]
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
        Ok(self.end_origin(node, creator))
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

impl<I: MonitorDataPart, O: MonitorDataPart, S> MonLnkTreeYieldState<Monitor<I, O, S>> {
    /// `erts_debug_monitor_tree_destroying_foreach`: the halves still in a tree whose
    /// destroying walk yielded.
    // Port of erts/emulator/beam/erl_monitor_link.c
    // (erts_debug_monitor_tree_destroying_foreach), OTP-29.1.1.
    pub fn debug_destroying_foreach(&mut self, mut f: impl FnMut(MonitorRef<'_, I, O, S>)) {
        for node in self.state_mut().remaining() {
            f(MonitorRef {
                node,
                _monitor: PhantomData,
            });
        }
    }
}
