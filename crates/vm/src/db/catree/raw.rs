//! Atomic CA-tree node links and thread-progress reclamation.
//! Port of erts/emulator/beam/erl_db_catree.c, OTP-29.1.1.

use super::{AvlLink, BaseNode, RouteKey, RouteNode, TreeDbTerm};
use crate::db::db_alloc::{erts_db_alc_mem_update, erts_db_alloc, erts_schedule_db_free};
use crate::db::flxctr::FlxCtr;
use arinsal_alloc::ethread::{
    ErtsMtx, ErtsRwMtx, EthrMutexGuard, EthrRwMutexReadGuard, EthrRwMutexWriteGuard,
};
use arinsal_alloc::typed::{ErtsAlcType, erts_free};
use arinsal_term::Term;
use arinsal_term::raw::BlockHeap;
use arinsal_thr_progress::ErtsThrPrgrLaterOp;
use std::mem::MaybeUninit;
use std::pin::Pin;
use std::ptr::NonNull;
use std::sync::atomic::{AtomicPtr, Ordering};

const _: () = assert!(align_of::<RouteNode>() <= align_of::<u64>());

impl BaseNode {
    fn rwlock(&self) -> Pin<&ErtsRwMtx> {
        // SAFETY: a published base node remains at its DB_TABLE allocation until reclamation.
        unsafe { Pin::new_unchecked(&self.lock) }
    }

    pub(super) fn try_read_root(&self) -> Option<BaseReadGuard<'_>> {
        Some(BaseReadGuard {
            base: self,
            _lock: self.rwlock().try_read()?,
        })
    }

    pub(super) fn read_root(&self) -> BaseReadGuard<'_> {
        BaseReadGuard {
            base: self,
            _lock: self.rwlock().read(),
        }
    }

    pub(super) fn try_write_root(&self) -> Option<BaseWriteGuard<'_>> {
        Some(BaseWriteGuard {
            base: self,
            _lock: self.rwlock().try_write()?,
        })
    }

    pub(super) fn write_root(&self) -> BaseWriteGuard<'_> {
        BaseWriteGuard {
            base: self,
            _lock: self.rwlock().write(),
        }
    }
}

// SAFETY: the base lock guards the root, and all other mutable fields are atomic.
unsafe impl Sync for BaseNode {}

pub(super) struct BaseReadGuard<'a> {
    base: &'a BaseNode,
    _lock: EthrRwMutexReadGuard<'a>,
}

impl std::ops::Deref for BaseReadGuard<'_> {
    type Target = AvlLink;

    fn deref(&self) -> &AvlLink {
        // SAFETY: the read lock keeps the root shared until the guard drops.
        unsafe { &*self.base.root.get() }
    }
}

pub(in crate::db) struct BaseWriteGuard<'a> {
    base: &'a BaseNode,
    _lock: EthrRwMutexWriteGuard<'a>,
}

impl std::ops::Deref for BaseWriteGuard<'_> {
    type Target = AvlLink;

    fn deref(&self) -> &AvlLink {
        // SAFETY: the write lock excludes all other root accesses.
        unsafe { &*self.base.root.get() }
    }
}

impl std::ops::DerefMut for BaseWriteGuard<'_> {
    fn deref_mut(&mut self) -> &mut AvlLink {
        // SAFETY: the write lock and mutable guard borrow give exclusive root access.
        unsafe { &mut *self.base.root.get() }
    }
}

impl RouteNode {
    pub(super) fn lock_route(&self) -> EthrMutexGuard<'_> {
        // SAFETY: a published route node's allocation remains pinned through reclamation.
        unsafe { Pin::new_unchecked(&self.lock) }.lock()
    }
}

impl Drop for RouteKey {
    // Port of erl_db_catree.c (destroy_route_key), OTP-29.1.1.
    fn drop(&mut self) {
        // SAFETY: the enclosing route allocation still owns the chain when it drops the key.
        unsafe { arinsal_term::raw::cleanup_off_heap(self.first_oh) };
    }
}

pub(super) struct Link(AtomicPtr<bool>);

#[derive(Clone, Copy)]
pub(super) enum NodeRef<'a> {
    Base(&'a BaseNode),
    Route(&'a RouteNode),
}

impl Link {
    // Port of erl_db_catree.c (create_base_node), OTP-29.1.1.
    pub(super) fn base(
        root: AvlLink,
        frequent_read: bool,
        force_split: bool,
        counters: &FlxCtr,
    ) -> Self {
        const { assert!(align_of::<BaseNode>() <= align_of::<u64>()) };
        let ptr = erts_db_alloc(ErtsAlcType::DB_TABLE, counters, sizeof_base_node())
            .cast::<BaseNode>()
            .as_ptr();
        let base = BaseNode::new(root, frequent_read, force_split);
        erts_db_alc_mem_update(counters, 0, base.lock.reader_array_size());
        // SAFETY: this new allocation is writable, properly aligned, and unpublished.
        unsafe { ptr.write(base) };
        ptr.expose_provenance();
        Self(AtomicPtr::new(ptr.cast()))
    }

    // Port of erl_db_catree.c (copy_route_key / create_route_node), OTP-29.1.1.
    pub(super) fn route(
        left: Self,
        right: Self,
        key: Term,
        size: usize,
        counters: &FlxCtr,
    ) -> Self {
        let ptr = erts_db_alloc(ErtsAlcType::DB_TABLE, counters, sizeof_route_node(size))
            .cast::<RouteNode>()
            .as_ptr();
        // SAFETY: the fresh allocation includes `size` following words used only by this copy.
        let words =
            unsafe { std::slice::from_raw_parts_mut(ptr.add(1).cast::<MaybeUninit<u64>>(), size) };
        let mut heap = BlockHeap::over_uninit(words);
        let term =
            arinsal_term::copy_struct(key, &mut heap, size).expect("valid CA-tree route key");
        let route = RouteNode {
            is_base_node: false,
            free_item: ErtsThrPrgrLaterOp::new(),
            lock: ErtsMtx::new(),
            is_valid: std::sync::atomic::AtomicBool::new(true),
            left,
            right,
            key: RouteKey {
                term,
                first_oh: heap.into_off_heap(),
                size,
            },
        };
        // SAFETY: the route allocation is unpublished and its prefix is aligned for RouteNode.
        unsafe { ptr.write(route) };
        ptr.expose_provenance();
        Self(AtomicPtr::new(ptr.cast()))
    }

    /// The linked node. As in erl_db_catree.c, the reader holds no delay handle: ETS BIFs run
    /// on managed scheduler threads, which pass no thread-progress point while they borrow the
    /// table, and removed route and base nodes are freed only by a thread-progress later op.
    pub(super) fn load<'a>(&'a self) -> NodeRef<'a> {
        let ptr = self.0.load(Ordering::Acquire);
        // SAFETY: acquire pairs with publication, and the reader's managed thread passes no
        // thread progress while it borrows the link, so a node unlinked meanwhile stays
        // allocated (see above). The linked node begins with its is_base_node flag.
        unsafe {
            if *ptr {
                NodeRef::Base(&*ptr.cast())
            } else {
                NodeRef::Route(&*ptr.cast())
            }
        }
    }

    pub(super) fn contains(&self, node: NodeRef<'_>) -> bool {
        std::ptr::eq(self.0.load(Ordering::Relaxed), node.ptr())
    }

    pub(super) fn publish(&self, new: Self) {
        self.0.store(new.0.into_inner(), Ordering::Release);
    }

    pub(super) fn publish_existing(&self, node: NodeRef<'_>) {
        self.0.store(node.ptr(), Ordering::Release);
    }

    // Port of erts/emulator/beam/erl_db_catree.c (db_free_table_continue_catree), OTP-29.1.1.
    pub(super) fn free_table_continue(
        &mut self,
        reds: &mut isize,
        counters: &FlxCtr,
        deleted: &mut usize,
    ) {
        let ptr = self.0.get_mut();
        // SAFETY: the exclusive table borrow owns the linked subtree, and previously retired
        // nodes are outside it. Each collapsed route is replaced before its allocation is freed.
        unsafe { free_subtree(ptr, reds, counters, deleted) };
    }
}

impl NodeRef<'_> {
    fn ptr(self) -> *mut bool {
        let address = match self {
            Self::Base(base) => std::ptr::from_ref(base).addr(),
            Self::Route(route) => std::ptr::from_ref(route).addr(),
        };
        // Recover the allocation's provenance, exposed at creation. The borrow alone would
        // not allow the eventual owner to drop the node in place after thread progress.
        std::ptr::with_exposed_provenance_mut(address)
    }

    pub(super) fn is_route(self, route: &RouteNode) -> bool {
        matches!(self, Self::Route(other) if std::ptr::eq(other, route))
    }

    // Port of erl_db_catree.c (split_catree / join_catree: erts_schedule_db_free of the node, then
    // the base node's rwmtx size), OTP-29.1.1.
    pub(super) fn retire(self, counters: &FlxCtr) {
        let address = NonNull::new(self.ptr().cast::<u8>()).expect("linked CA-tree node");
        match self {
            Self::Base(base) => {
                erts_schedule_db_free(
                    counters,
                    do_free_base_node,
                    address,
                    base.free_item.as_list_node(),
                    sizeof_base_node(),
                );
                erts_db_alc_mem_update(counters, base.lock.reader_array_size(), 0);
            }
            Self::Route(route) => erts_schedule_db_free(
                counters,
                do_free_route_node,
                address,
                route.free_item.as_list_node(),
                sizeof_route_node(route.key.size),
            ),
        }
    }
}

// Port of erl_db_catree.c (sizeof_base_node): `offsetof(DbTableCATreeNode, u.base.end_of_struct__)`.
// `free_item` is the last field of `BaseNode`, as in the C struct.
pub(super) const fn sizeof_base_node() -> usize {
    size_of::<BaseNode>()
}

// Port of erl_db_catree.c (sizeof_route_node): the route node followed by its key's heap words.
pub(super) const fn sizeof_route_node(key_size: usize) -> usize {
    size_of::<RouteNode>() + size_of::<u64>() * key_size
}

// Port of erl_db_catree.c (do_free_base_node), OTP-29.1.1.
fn do_free_base_node(data: *mut ()) {
    // SAFETY: the unlinked base's only later op owns it after all readers passed it.
    unsafe { release(data.cast::<BaseNode>()) };
}

// Port of erl_db_catree.c (do_free_route_node), OTP-29.1.1.
fn do_free_route_node(data: *mut ()) {
    // SAFETY: the unlinked route's only later op owns it after all readers passed it.
    unsafe { release(data.cast::<RouteNode>()) };
}

// Port of erl_db_catree.c (free_catree_base_node), OTP-29.1.1.
unsafe fn free_catree_base_node(counters: &FlxCtr, base: *mut BaseNode) {
    // SAFETY: the caller owns the intact, unlinked base node.
    unsafe {
        erts_db_alc_mem_update(
            counters,
            sizeof_base_node() + (*base).lock.reader_array_size(),
            0,
        );
        do_free_base_node(base.cast());
    }
}

// Port of erl_db_catree.c (free_catree_route_node), OTP-29.1.1.
unsafe fn free_catree_route_node(counters: &FlxCtr, route: *mut RouteNode) {
    // SAFETY: the caller owns the intact, unlinked route node.
    unsafe {
        erts_db_alc_mem_update(counters, sizeof_route_node((*route).key.size), 0);
        do_free_route_node(route.cast());
    }
}

unsafe fn release<T>(ptr: *mut T) {
    // SAFETY: the caller owns the intact CA-tree node and the DB_TABLE allocation.
    unsafe {
        ptr.drop_in_place();
        erts_free(ErtsAlcType::DB_TABLE, NonNull::new_unchecked(ptr.cast()));
    }
}

// Port of erl_db_catree.c (db_free_table_continue_catree), OTP-29.1.1.
unsafe fn free_subtree(
    link: &mut *mut bool,
    reds: &mut isize,
    counters: &FlxCtr,
    deleted: &mut usize,
) {
    use crate::db::NITEMS_COUNTER_ID;
    if link.is_null() {
        return;
    }
    // SAFETY: the exclusive table owner owns each still-linked node and its descendants.
    unsafe {
        let mut free_objects = |base: *mut bool, reds: &mut isize| {
            free_base_objects(
                (*base.cast::<BaseNode>()).root.get_mut(),
                true,
                reds,
                &mut |object| {
                    counters.add(NITEMS_COUNTER_ID, -1);
                    crate::db::dbterm::db_free_term(counters, object);
                    *deleted += 1;
                },
            );
        };

        if **link {
            free_objects(*link, reds);
            if *reds < 0 {
                return;
            }
        } else {
            let mut routes = [std::ptr::null_mut::<*mut bool>(); crate::db::dbterm::STACK_NEED];
            let mut depth = 0;
            let mut node = std::ptr::from_mut(link);
            loop {
                let route = (*node).cast::<RouteNode>();
                let left = std::ptr::from_mut((*route).left.0.get_mut());
                let right = std::ptr::from_mut((*route).right.0.get_mut());
                if !**left {
                    routes[depth] = node;
                    depth += 1;
                    node = left;
                    continue;
                }
                if !**right {
                    routes[depth] = node;
                    depth += 1;
                    node = right;
                    continue;
                }

                free_objects(*left, reds);
                if *reds < 0 {
                    return;
                }
                free_objects(*right, reds);
                if *reds < 0 {
                    return;
                }

                *node = *left;
                free_catree_base_node(counters, (*right).cast());
                free_catree_route_node(counters, route);
                if depth == 0 {
                    break;
                }

                *reds -= 2;
                if *reds < 0 {
                    return;
                }
                depth -= 1;
                node = routes[depth];
            }
        }
        free_catree_base_node(counters, (*link).cast());
        *link = std::ptr::null_mut();
    }
}

// Port of erl_db_catree.c (do_delete_base_node_cont), OTP-29.1.1.
fn free_base_objects(
    link: &mut AvlLink,
    root: bool,
    reds: &mut isize,
    free: &mut impl FnMut(TreeDbTerm),
) {
    if let Some(node) = link.as_mut() {
        free_base_objects(&mut node.prefix.left, false, reds, free);
        if *reds < 0 {
            return;
        }
        free_base_objects(&mut node.prefix.right, false, reds, free);
        if *reds < 0 {
            return;
        }
        free(link.take().expect("visited a linked CA-tree object"));
        *reds -= isize::from(!root);
    }
}
