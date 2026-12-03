//! Atomic CA-tree node links and thread-progress reclamation.
//! Port of erts/emulator/beam/erl_db_catree.c, OTP-29.1.1.

use super::{BaseNode, RouteKey, RouteNode, TreeDbTerm};
use arinsal_alloc::typed::{ErtsAlcType, erts_alloc_enomem, erts_alloc_fnf, erts_free};
use arinsal_drv::misc_aux_work::erts_schedule_thr_prgr_later_cleanup_op_from_thread;
use arinsal_term::Term;
use arinsal_term::raw::BlockHeap;
use arinsal_thr_progress::{ErtsThrPrgrLaterOp, UnmanagedDelay};
use std::mem::MaybeUninit;
use std::ptr::NonNull;
use std::sync::Mutex;
use std::sync::atomic::{AtomicPtr, Ordering};

const _: () = assert!(align_of::<RouteNode>() <= align_of::<u64>());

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
    pub(super) fn base(base: BaseNode) -> Self {
        Self(AtomicPtr::new(allocate(base)))
    }

    // Port of erl_db_catree.c (copy_route_key / create_route_node), OTP-29.1.1.
    pub(super) fn route(left: Self, right: Self, key: Term, size: usize) -> Self {
        let ptr = alloc_db_table(route_size(size))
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
            lock: Mutex::new(true),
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

    pub(super) fn load<'a>(&'a self, _progress: &'a UnmanagedDelay<'_>) -> NodeRef<'a> {
        let ptr = self.0.load(Ordering::Acquire);
        // SAFETY: acquire pairs with publication, and thread progress keeps removed nodes
        // allocated through this traversal. The linked node begins with its is_base_node flag.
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
        base_words: isize,
        counters: &crate::flxctr::FlxCtr,
        deleted: &mut usize,
    ) {
        let ptr = self.0.get_mut();
        // SAFETY: the exclusive table borrow owns the linked subtree, and previously retired
        // nodes are outside it. Each collapsed route is replaced before its allocation is freed.
        unsafe { free_subtree(ptr, reds, base_words, counters, deleted) };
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

    // Port of erl_db.h (erts_schedule_db_free) and erl_db_catree.c (split_catree / join_catree).
    pub(super) fn retire(self) {
        let address = self.ptr().cast();
        match self {
            Self::Base(base) => erts_schedule_thr_prgr_later_cleanup_op_from_thread(
                free_base,
                address,
                base.free_item.as_list_node(),
                size_of::<BaseNode>(),
            ),
            Self::Route(route) => erts_schedule_thr_prgr_later_cleanup_op_from_thread(
                free_route,
                address,
                route.free_item.as_list_node(),
                route_size(route.key.size),
            ),
        }
    }
}

fn route_size(words: usize) -> usize {
    size_of::<RouteNode>() + size_of::<u64>() * words
}

fn alloc_db_table(bytes: usize) -> NonNull<u8> {
    erts_alloc_fnf(ErtsAlcType::DB_TABLE, bytes)
        .unwrap_or_else(|_| erts_alloc_enomem(ErtsAlcType::DB_TABLE, bytes))
}

// Port of erl_db_catree.c (create_base_node), OTP-29.1.1.
fn allocate<T>(value: T) -> *mut bool {
    const { assert!(align_of::<T>() <= align_of::<u64>()) };
    let ptr = alloc_db_table(size_of::<T>()).cast::<T>().as_ptr();
    // SAFETY: the new DB_TABLE allocation is suitably aligned and large enough for T.
    unsafe { ptr.write(value) };
    ptr.expose_provenance();
    ptr.cast()
}

fn free_base(data: *mut ()) {
    // SAFETY: the unlinked base's only later op owns it after all readers passed it.
    unsafe { release(data.cast::<BaseNode>()) };
}

fn free_route(data: *mut ()) {
    // SAFETY: the unlinked route's only later op owns it after all readers passed it.
    unsafe { release(data.cast::<RouteNode>()) };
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
    base_words: isize,
    counters: &crate::flxctr::FlxCtr,
    deleted: &mut usize,
) {
    use crate::{MEM_COUNTER_ID, NITEMS_COUNTER_ID};
    if link.is_null() {
        return;
    }
    // SAFETY: the exclusive table owner owns each still-linked node and its descendants.
    unsafe {
        let mut free_objects = |base: *mut bool, reds: &mut isize| {
            (*base.cast::<BaseNode>())
                .root
                .get_mut()
                .free_base_continue(reds, |object: TreeDbTerm| {
                    counters.add(NITEMS_COUNTER_ID, -1);
                    counters.add(MEM_COUNTER_ID, -(object.db_size_words() as isize));
                    *deleted += 1;
                });
        };

        if **link {
            free_objects(*link, reds);
            if *reds < 0 {
                return;
            }
        } else {
            let mut routes = [std::ptr::null_mut::<*mut bool>(); crate::dbterm::STACK_NEED];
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
                let words = super::CATree::route_memory_words((*route).key.size);
                release((*right).cast::<BaseNode>());
                release(route);
                counters.add(MEM_COUNTER_ID, -words - base_words);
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
        release(link.cast::<BaseNode>());
        *link = std::ptr::null_mut();
        counters.add(MEM_COUNTER_ID, -base_words);
    }
}
