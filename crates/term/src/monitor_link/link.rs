//! Links: the local and external link allocations, the owned and borrowed link handles and the
//! per-process link tree operations.
//!
//! Port of erts/emulator/beam/erl_monitor_link.h and erl_monitor_link.c (`ErtsILink`,
//! `ErtsELink`, `erts_link_*`), OTP-29.1.1.

use super::raw::{elink_release, node_flags, node_to_main, set_node_flags};
use super::{
    ContainedNode, MonLnkDistPtr, MonLnkNode, MonLnkTree, MonLnkTreeYieldState, MonitorOther,
    NodeHandle, NodePtr, PidOrder, dl_list_delete, dl_list_insert, node_flag, node_other,
    node_type, raw,
};
use arinsal_term::Term;
use std::marker::PhantomData;
use std::mem::{MaybeUninit, offset_of};
use std::ptr::NonNull;
use std::sync::atomic::AtomicU32;

/// A local link (`ErtsILink`): one `ERTS_ALC_T_LINK` block owned by whoever holds the link
/// (a link tree or a signal queue), without a reference count.
// Port of erts/emulator/beam/erl_monitor_link.h (ErtsILink), OTP-29.1.1.
#[repr(C)]
pub(super) struct ILink {
    link: MonLnkNode,
    /// The id of the unlink operation in progress, 0 when none.
    pub(super) unlinking: u64,
}

// erl_alloc.c erts_alloc_init: fix_type_sizes[LINK] = sizeof(ErtsILink).
const _: () = assert!(size_of::<ILink>() == arinsal_alloc::typed::LINK_SIZE);

/// `ERTS_ALC_T_LINK`, as the fix_alloc type parameter of [`ILink`] blocks.
const ILINK_ALC_TYPE: u32 = arinsal_alloc::typed::ErtsAlcType::LINK.number();

impl MonLnkTreeYieldState<Link> {
    /// `erts_debug_link_tree_destroying_foreach`: the links still in a tree whose destroying
    /// walk yielded.
    // Port of erts/emulator/beam/erl_monitor_link.c
    // (erts_debug_link_tree_destroying_foreach), OTP-29.1.1.
    pub fn debug_destroying_foreach(&mut self, mut f: impl FnMut(LinkRef<'_>)) {
        for node in self.state_mut().remaining() {
            f(LinkRef {
                node,
                _link: PhantomData,
            });
        }
    }
}

/// An external link (`ErtsELink`): both halves in one allocation shared by reference count.
#[repr(C)]
pub(super) struct ELink {
    /// `ld.proc`: held in the process link tree, keyed by the external pid.
    pub(super) proc_half: MonLnkNode,
    /// `ld.dist`: held by the dist entry; its other item is the local pid.
    pub(super) dist_half: MonLnkNode,
    /// `ld.refc`.
    pub(super) reference_count: AtomicU32,
    /// `ohhp`: off-heap chain for the external term in `heap`.
    pub(super) off_heap: usize,
    /// `dist`.
    pub(super) dist: Option<MonLnkDistPtr>,
    /// `unlinking`.
    pub(super) unlinking: u64,
    /// `heap`: the key of `proc_half`.
    pub(super) heap: [MaybeUninit<u64>; raw::EXTERNAL_PID_HEAP_SIZE],
}

/// A link half owned by the process at one end, or by a dist entry (`ErtsLink`): one node of
/// an `ErtsILink` (local link) or of an `ErtsELink` (external link, `ERTS_ML_FLG_EXTENDED`).
pub struct Link {
    node: NodePtr,
}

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
        });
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
        let (proc_half, dist_half) = raw::alloc_external_link(
            ELink {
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
                off_heap: 0,
                dist: None,
                unlinking: 0,
                heap: [MaybeUninit::uninit(); raw::EXTERNAL_PID_HEAP_SIZE],
            },
            other,
        );
        (Self { node: proc_half }, Self { node: dist_half })
    }

    /// Port of erts/emulator/beam/erl_monitor_link.h (erts_link_release_both), OTP-29.1.1.
    pub fn release_both(first: Self, second: Self) {
        debug_assert_eq!(node_to_main(first.node), node_to_main(second.node));
        let node = first.into_node();
        std::mem::forget(second);
        if node_flags(node) & node_flag::EXTENDED != 0 {
            elink_release(node, 2);
        } else {
            unreachable!("only an external link has two halves");
        }
    }

    /// Port of erts/emulator/beam/erl_monitor_link.h (erts_link_dist_insert), OTP-29.1.1:
    /// put this dist half into the connection's link list unless the connection is dead, in
    /// which case the half comes back.
    pub fn dist_insert(self, dist: MonLnkDistPtr) -> Result<(), Self> {
        let elink = elink_of(self.node).expect("dist insert of an external link");
        debug_assert_eq!(
            node_flags(self.node) & node_flag::TYPE_MASK,
            node_type::LINK_DIST_PROC
        );
        let alive = dist.lock();
        if !alive.is_alive() {
            return Err(self);
        }
        raw::set_link_dist(elink, dist);
        dist.inc_refc();
        let node = self.into_node();
        dist.roots.with_live(&alive, |roots| {
            dl_list_insert(&mut roots.links, node);
            set_node_flags(node, node_flags(node) | node_flag::IN_TABLE);
        });
        Ok(())
    }

    /// `erts_link_dist_delete(erts_link_to_other(lnk))` on the proc half of an external link:
    /// `1` when the dist half left its connection's list now (the list's reference passes to
    /// the caller), `0` when the connection is dead or the half is not in its list, `-1` when
    /// the link has no dist record (never inserted: the dist half's reference stayed with
    /// the link).
    // Port of erts/emulator/beam/erl_monitor_link.h (erts_link_dist_delete), OTP-29.1.1.
    pub fn dist_delete_other(&self) -> i32 {
        let elink = elink_of(self.node).expect("dist delete of an external link");
        let Some(dist) = raw::elink_dist(elink) else {
            return -1;
        };
        debug_assert_eq!(
            node_flags(self.node) & node_flag::TYPE_MASK,
            node_type::LINK_DIST_PROC
        );
        let node = raw::elink_dist_half(elink);
        let alive = dist.lock();
        let delete = alive.is_alive() && node_flags(node) & node_flag::IN_TABLE != 0;
        if delete {
            dist.roots.with_live(&alive, |roots| {
                dl_list_delete(&mut roots.links, node);
                set_node_flags(node, node_flags(node) & !node_flag::IN_TABLE);
            });
        }
        i32::from(delete)
    }

    /// Release the proc half of an external link by the result of
    /// [`Link::dist_delete_other`]: `if (erts_link_dist_delete(dlnk)) erts_link_release_both
    /// else erts_link_release`.
    pub fn release_external(self, dist_deleted: i32) {
        let node = self.into_node();
        elink_release(node, if dist_deleted != 0 { 2 } else { 1 });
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

pub(super) fn elink_of(node: NodePtr) -> Option<NonNull<ELink>> {
    (node_flags(node) & node_flag::EXTENDED != 0).then(|| node_to_main(node).cast::<ELink>())
}

/// A borrowed link.
#[derive(Clone, Copy)]
pub struct LinkRef<'a> {
    pub(super) node: NodePtr,
    pub(super) _link: PhantomData<&'a Link>,
}

impl<'a> LinkRef<'a> {
    /// `lnk->flags` (`ErtsMonLnkNode.flags` in erl_monitor_link.h).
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

    /// `erts_link_size(lnk)`: an internal link is one `ErtsLink`; an external link is its
    /// share of the `ErtsELink` block, the inline external pid included.
    // Port of erts/emulator/beam/erl_monitor_link.c:1589 (erts_link_size), OTP-29.1.1.
    pub fn size(self) -> usize {
        match elink_of(self.node) {
            None => std::mem::size_of::<MonLnkNode>(),
            Some(elink) => std::mem::size_of::<ELink>() / raw::elink_refc(elink) as usize,
        }
    }

    /// A link half queued as a signal in an intrusive queue (`(ErtsLink *) sig`).
    ///
    /// Contract: `header` is the node of a queued link signal, written by `into_signal_header`
    /// of a link half, and stays queued for `'a`.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c (erts_proc_sig_debug_foreach_sig),
    // OTP-29.1.1.
    pub fn from_queued_signal(header: NonNull<u8>) -> Self {
        Self {
            node: header.cast(),
            _link: PhantomData,
        }
    }

    /// `lnk->flags |= ERTS_ML_FLG_DBG_VISITED` on this half; of both halves of an external link
    /// when `both` is set (`elnk->ld.proc.flags` and `elnk->ld.dist.flags`). The caller blocks
    /// thread progress.
    // Port of erts/emulator/beam/erl_node_tables.c (insert_link_data), OTP-29.1.1.
    pub fn set_dbg_visited(self, both: bool) {
        self.update_dbg_visited(both, true);
    }

    /// `ERTS_ML_FLG_DBG_VISITED` cleared on this half, or on both halves of an external link.
    // Port of erts/emulator/beam/erl_node_tables.c (clear_visited_link), OTP-29.1.1.
    pub fn clear_dbg_visited(self) {
        self.update_dbg_visited(self.is_external(), false);
    }

    fn update_dbg_visited(self, both: bool, set: bool) {
        let update = |node: NodePtr| {
            let flags = node_flags(node);
            set_node_flags(
                node,
                if set {
                    flags | node_flag::DBG_VISITED
                } else {
                    flags & !node_flag::DBG_VISITED
                },
            );
        };
        update(self.node);
        if both {
            let elink = elink_of(self.node).expect("ERTS_ML_FLG_EXTENDED link");
            update(raw::elink_other_half(elink, self.node));
        }
    }

    /// `ERTS_ML_FLG_EXTENDED`: a half of an external link.
    pub fn is_external(self) -> bool {
        node_flags(self.node) & node_flag::EXTENDED != 0
    }

    /// `(UWord) lnk`, or `(UWord) erts_link_to_elink(lnk)` of an external link: the `id` of an
    /// `erl_link` tuple.
    // Port of erts/emulator/beam/erl_bif_info.c (make_one_lnk_element), OTP-29.1.1.
    pub fn address(self) -> usize {
        elink_of(self.node).map_or_else(|| self.node.addr().get(), |elink| elink.addr().get())
    }

    /// The external pid of an external link (`erts_link_to_elink(lnk)->ld.proc.other.item`).
    pub fn external_pid(self) -> Option<Term> {
        elink_of(self.node).map(raw::elink_pid)
    }

    /// The local pid of an external link (`ld.dist.other.item`).
    pub fn external_local(self) -> Option<Term> {
        elink_of(self.node).map(|elink| node_other(raw::elink_dist_half(elink)))
    }

    /// `erts_link_to_other(lnk, NULL)->other.item` of an external link half: the item of the
    /// half the other end holds.
    // Port of erts/emulator/beam/erl_monitor_link.h (erts_link_to_other), OTP-29.1.1.
    pub fn other_half_item(self) -> Term {
        let elink = elink_of(self.node).expect("ERTS_ML_FLG_EXTENDED link");
        node_other(raw::elink_other_half(elink, self.node))
    }
}

/// A mutably borrowed link.
pub struct LinkMut<'a> {
    pub(super) node: NodePtr,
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

    /// Port of erts/emulator/beam/erl_monitor_link.c (erts_link_set_dead_dist), OTP-29.1.1.
    pub fn set_dead_dist(&mut self, nodename: u32) {
        let elink = elink_of(self.node).expect("dead dist on an external link");
        debug_assert_eq!(
            node_flags(self.node) & node_flag::TYPE_MASK,
            node_type::LINK_DIST_PROC
        );
        raw::set_link_dist(elink, MonLnkDistPtr::dead(nodename));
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
