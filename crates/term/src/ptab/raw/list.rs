//! `ptab->list.data` of erl_ptab.h: the table's rwmtx and the deleted list it guards.
// Port of erts/emulator/beam/erl_ptab.h (ErtsPTab.list.data) and erl_ptab.c
// (ErtsPTabDeletedElement, save_deleted_element, cleanup_ptab_list_bif_data,
// ptab_list_bif_engine INITIALIZING / INSPECTING_DELETED), OTP-29.1.1.

use super::super::PtabListDeleted;
use crate::Term;
use arinsal_alloc::ethread::{
    ErtsRwMtx, EthrRwMutexLived, EthrRwMutexOptions, EthrRwMutexReadGuard, EthrRwMutexType,
    EthrRwMutexWriteGuard,
};
use arinsal_alloc::typed::{ErtsAlcType, erts_alloc_enomem, erts_alloc_fnf, erts_free};
use std::cell::UnsafeCell;
use std::pin::Pin;
use std::ptr::{self, NonNull};
use std::sync::atomic::AtomicU64;

/// `struct ErtsPTabDeletedElement_`: a deleted table element (`ix >= 0`) or the marker of one
/// list BIF invocation (`ix == -1`), allocated as `ERTS_ALC_T_PTAB_LIST_DEL`.
#[repr(C)]
struct ErtsPTabDeletedElement {
    next: *mut ErtsPTabDeletedElement,
    prev: *mut ErtsPTabDeletedElement,
    ix: i32,
    u: ErtsPTabDeletedElementU,
}

#[repr(C)]
union ErtsPTabDeletedElementU {
    element: DeletedElementData,
    bif_invocation: BifInvocationData,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct DeletedElementData {
    id: Term,
    inserted: u64,
    deleted: u64,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct BifInvocationData {
    interval: u64,
}

type Node = *mut ErtsPTabDeletedElement;

// Node field access. Contract of each: `p` is a live PTAB_LIST_DEL node linked into (or being
// linked into) a deleted list whose rwmtx the caller holds exclusively, or a node of the
// caller's private free list.

fn next(p: Node) -> Node {
    // SAFETY: the node contract above.
    unsafe { (*p).next }
}

fn set_next(p: Node, value: Node) {
    // SAFETY: the node contract above.
    unsafe { (*p).next = value };
}

fn prev(p: Node) -> Node {
    // SAFETY: the node contract above.
    unsafe { (*p).prev }
}

fn set_prev(p: Node, value: Node) {
    // SAFETY: the node contract above.
    unsafe { (*p).prev = value };
}

fn ix(p: Node) -> i32 {
    // SAFETY: the node contract above.
    unsafe { (*p).ix }
}

/// `ptdep->u.element` of a node with `ix >= 0`.
fn element(p: Node) -> DeletedElementData {
    // SAFETY: the node contract above.
    let u = unsafe { &(*p).u };
    // SAFETY: a node with `ix >= 0` was written with the `element` member.
    unsafe { u.element }
}

/// `ptdep->u.bif_invocation.interval` of a marker (`ix == -1`).
fn bif_invocation_interval(p: Node) -> u64 {
    // SAFETY: the node contract above.
    let u = unsafe { &(*p).u };
    // SAFETY: a marker node was written with the `bif_invocation` member.
    unsafe { u.bif_invocation }.interval
}

/// `ptab->list.data.deleted`.
struct ErtsPTabDeletedList {
    start: Node,
    end: Node,
}

/// `erts_alloc(ERTS_ALC_T_PTAB_LIST_DEL, sizeof(ErtsPTabDeletedElement))`, written in full.
fn alloc_deleted_element(value: ErtsPTabDeletedElement) -> NonNull<ErtsPTabDeletedElement> {
    let size = size_of::<ErtsPTabDeletedElement>();
    let ptdep = erts_alloc_fnf(ErtsAlcType::PTAB_LIST_DEL, size)
        .unwrap_or_else(|_| erts_alloc_enomem(ErtsAlcType::PTAB_LIST_DEL, size))
        .cast::<ErtsPTabDeletedElement>();
    // SAFETY: a fresh, word-aligned block of the node's size, not yet linked.
    unsafe { ptdep.write(value) };
    ptdep
}

/// `erts_free(ERTS_ALC_T_PTAB_LIST_DEL, ptdep)`; `ptdep` came from [`alloc_deleted_element`]
/// and is linked from nowhere.
fn free_deleted_element(ptdep: Node) {
    erts_free(
        ErtsAlcType::PTAB_LIST_DEL,
        NonNull::new(ptdep.cast()).expect("deleted element is non-null"),
    );
}

/// `ptab->list.data.rwmtx` and `ptab->list.data.deleted`: erts guards the deleted list with
/// this rwmtx alone (write lock to change it, any lock to test `deleted.end != NULL`).
pub struct PtabListData {
    rwmtx: ErtsRwMtx,
    /// `ptab->list.data.interval`: read into each new element's `started_interval`, stepped by
    /// a list BIF invocation and by each chunk it inspects.
    interval: AtomicU64,
    deleted: UnsafeCell<ErtsPTabDeletedList>,
}

// SAFETY: `deleted` and the nodes it links are reached only under `rwmtx`: shared for the
// `deleted.end` test, exclusive for every change.
unsafe impl Sync for PtabListData {}
// SAFETY: as above; the nodes are erts_alloc blocks owned by the list, not by a thread.
unsafe impl Send for PtabListData {}

/// `ptlbdp->bif_invocation`: this invocation's marker node in the deleted list. Only
/// [`PtabListData::inspect_deleted`] (done) and [`PtabListData::cleanup_bif_invocation`]
/// release it.
pub struct PtabBifInvocation(NonNull<ErtsPTabDeletedElement>);

// SAFETY: the node is linked into the table's deleted list and touched only under its rwmtx.
unsafe impl Send for PtabBifInvocation {}
// SAFETY: as for `Send`; the handle has no `&self` access to the node.
unsafe impl Sync for PtabBifInvocation {}

/// `erts_rwmtx_rlock(&ptab->list.data.rwmtx)` held; dropping it is `erts_rwmtx_runlock`.
#[must_use]
pub struct PtabListRead<'a> {
    deleted: &'a UnsafeCell<ErtsPTabDeletedList>,
    _guard: EthrRwMutexReadGuard<'a>,
}

/// `erts_rwmtx_rwlock(&ptab->list.data.rwmtx)` held; dropping it is `erts_rwmtx_rwunlock`.
#[must_use]
pub struct PtabListWrite<'a> {
    deleted: &'a UnsafeCell<ErtsPTabDeletedList>,
    _guard: EthrRwMutexWriteGuard<'a>,
}

impl PtabListWrite<'_> {
    /// `ptab->list.data.deleted`, exclusively.
    fn list(&mut self) -> &mut ErtsPTabDeletedList {
        // SAFETY: `_guard` holds the rwmtx exclusively and `&mut self` is the only borrow.
        unsafe { &mut *self.deleted.get() }
    }
}

impl PtabListData {
    /// `erts_rwmtx_init_opt` with `ERTS_RWMTX_TYPE_EXTREMELY_FREQUENT_READ` and
    /// `ERTS_RWMTX_LONG_LIVED`, and an empty deleted list.
    // Port of erts/emulator/beam/erl_ptab.c (erts_ptab_init_table), OTP-29.1.1.
    pub fn new() -> Self {
        Self {
            rwmtx: ErtsRwMtx::with_options(EthrRwMutexOptions {
                kind: EthrRwMutexType::ExtremelyFrequentRead,
                lived: EthrRwMutexLived::Long,
                ..Default::default()
            }),
            interval: AtomicU64::new(0),
            deleted: UnsafeCell::new(ErtsPTabDeletedList {
                start: ptr::null_mut(),
                end: ptr::null_mut(),
            }),
        }
    }

    /// `&ptab->list.data.interval`.
    pub fn interval(&self) -> &AtomicU64 {
        &self.interval
    }

    fn rwmtx(&self) -> Pin<&ErtsRwMtx> {
        // SAFETY: a ptab is created once into its static (`erts_proc`, `erts_port`) and never
        // moved; its rwmtx is not locked before that.
        unsafe { Pin::new_unchecked(&self.rwmtx) }
    }

    /// `erts_rwmtx_rlock(&ptab->list.data.rwmtx)`.
    pub fn read(&self) -> PtabListRead<'_> {
        PtabListRead {
            _guard: self.rwmtx().read(),
            deleted: &self.deleted,
        }
    }

    /// `erts_rwmtx_rwlock(&ptab->list.data.rwmtx)`.
    pub fn write(&self) -> PtabListWrite<'_> {
        PtabListWrite {
            _guard: self.rwmtx().write(),
            deleted: &self.deleted,
        }
    }

    /// `INSPECTING_DELETED`: reports the elements deleted during the table scan that were
    /// alive at the invocation and deleted before their chunk was inspected, frees the leading
    /// deleted elements nobody else needs, and moves the marker to where it stopped. When the
    /// list end is reached the marker is freed and `*invocation` becomes `None`. Returns the
    /// reductions spent.
    // Port of erts/emulator/beam/erl_ptab.c:1046-1203 (ptab_list_bif_engine,
    // INSPECTING_DELETED), OTP-29.1.1.
    pub fn inspect_deleted(
        &self,
        invocation: &mut Option<PtabBifInvocation>,
        chunk: &[u64],
        chunk_size: u32,
        max_reds: u32,
        mut append_id: impl FnMut(Term),
    ) -> u32 {
        const INSPECT_DELETED_PER_RED: u32 = 10;
        const TAB_FREE_DELETED_REDS: u32 = 1;
        let bif_invocation = invocation
            .as_ref()
            .expect("INSPECTING_DELETED has a bif invocation")
            .0
            .as_ptr();
        let mut reds = 0_u32;
        let mut free_deleted = false;
        let mut free_list: Node = ptr::null_mut();
        // Every node linked from the list, and this invocation's marker, is a live
        // PTAB_LIST_DEL block that only this section reads or changes under the write lock.
        let mut guard = self.write();
        let list = guard.list();
        let mut ptdep = bif_invocation;
        let invocation_interval = bif_invocation_interval(ptdep);
        if !prev(ptdep).is_null() {
            set_next(prev(ptdep), next(ptdep));
        } else {
            debug_assert!(list.start == ptdep);
            list.start = next(ptdep);
            if !list.start.is_null() && ix(list.start) >= 0 {
                free_list = list.start;
                free_deleted = true;
            }
        }
        if !next(ptdep).is_null() {
            set_prev(next(ptdep), prev(ptdep));
        } else {
            list.end = prev(ptdep);
        }
        ptdep = next(ptdep);

        let mut i = 0;
        while reds < max_reds && !ptdep.is_null() {
            if ix(ptdep) < 0 {
                if free_deleted {
                    debug_assert!(!free_list.is_null() && !prev(ptdep).is_null());
                    set_next(prev(ptdep), ptr::null_mut()); // end of free_list
                    list.start = ptdep;
                    set_prev(ptdep, ptr::null_mut());
                    free_deleted = false;
                }
            } else {
                let element = element(ptdep);
                let pix = usize::try_from(ix(ptdep)).expect("deleted element index");
                let chunk_interval = chunk[pix / chunk_size as usize];
                if element.inserted < invocation_interval && element.deleted < chunk_interval {
                    append_id(element.id);
                }
                i += 1;
                if i == INSPECT_DELETED_PER_RED {
                    reds += 1;
                    i = 0;
                }
                if free_deleted {
                    reds += TAB_FREE_DELETED_REDS;
                }
            }
            ptdep = next(ptdep);
        }

        if free_deleted {
            debug_assert!(!free_list.is_null());
            list.start = ptdep;
            if ptdep.is_null() {
                list.end = ptr::null_mut();
            } else {
                debug_assert!(!prev(ptdep).is_null());
                set_next(prev(ptdep), ptr::null_mut()); // end of free_list
                set_prev(ptdep, ptr::null_mut());
            }
        }

        if ptdep.is_null() {
            // Done.
            set_next(bif_invocation, free_list);
            free_list = bif_invocation;
            *invocation = None;
        } else {
            // Link in bif_invocation again where we left off.
            set_prev(bif_invocation, prev(ptdep));
            set_next(bif_invocation, ptdep);
            set_prev(ptdep, bif_invocation);
            if !prev(bif_invocation).is_null() {
                set_next(prev(bif_invocation), bif_invocation);
            } else {
                debug_assert!(list.start == ptdep);
                list.start = bif_invocation;
            }
        }
        drop(guard);
        // The free_list is unlinked from the table: erts frees it after releasing the table
        // lock, since free() is not for free.
        while !free_list.is_null() {
            let ptdep = free_list;
            free_list = next(ptdep);
            free_deleted_element(ptdep);
        }
        reds
    }

    /// `cleanup_ptab_list_bif_data` for an invocation that still owns its marker.
    // Port of erts/emulator/beam/erl_ptab.c:821-871 (cleanup_ptab_list_bif_data), OTP-29.1.1.
    pub fn cleanup_bif_invocation(&self, invocation: PtabBifInvocation) {
        // `invocation` is linked into the list and every node reached from it is a live
        // PTAB_LIST_DEL block, changed only under the write lock.
        let mut guard = self.write();
        let list = guard.list();
        let mut ptdep = invocation.0.as_ptr();
        if !prev(ptdep).is_null() {
            // Only remove this bif invocation when we have preceding invocations.
            set_next(prev(ptdep), next(ptdep));
            if !next(ptdep).is_null() {
                set_prev(next(ptdep), prev(ptdep));
            } else {
                list.end = prev(ptdep);
            }
            free_deleted_element(ptdep);
        } else {
            // Free all elements until next bif invocation is found.
            debug_assert!(list.start == ptdep);
            loop {
                let fptdep = ptdep;
                ptdep = next(ptdep);
                free_deleted_element(fptdep);
                if ptdep.is_null() || ix(ptdep) < 0 {
                    break;
                }
            }
            list.start = ptdep;
            if !ptdep.is_null() {
                set_prev(ptdep, ptr::null_mut());
            } else {
                list.end = ptr::null_mut();
            }
        }
    }
}

impl Default for PtabListData {
    fn default() -> Self {
        Self::new()
    }
}

impl PtabListRead<'_> {
    /// `ptab->list.data.deleted.end != NULL`: a list BIF invocation is in progress.
    pub fn has_deleted_end(&self) -> bool {
        // SAFETY: `_guard` holds the rwmtx shared; no writer runs.
        unsafe { !(*self.deleted.get()).end.is_null() }
    }
}

impl PtabListWrite<'_> {
    /// `ptab->list.data.deleted.end != NULL`.
    pub fn has_deleted_end(&mut self) -> bool {
        !self.list().end.is_null()
    }

    /// Appends this invocation's marker, `ix = -1` at `interval`, to the deleted list.
    // Port of erts/emulator/beam/erl_ptab.c:923-950 (ptab_list_bif_engine, INITIALIZING),
    // OTP-29.1.1.
    pub fn insert_bif_invocation(&mut self, interval: u64) -> PtabBifInvocation {
        let list = self.list();
        let ptdep = alloc_deleted_element(ErtsPTabDeletedElement {
            next: ptr::null_mut(),
            prev: list.end,
            ix: -1,
            u: ErtsPTabDeletedElementU {
                bif_invocation: BifInvocationData { interval },
            },
        });
        if !list.end.is_null() {
            set_next(list.end, ptdep.as_ptr());
        } else {
            list.start = ptdep.as_ptr();
        }
        list.end = ptdep.as_ptr();
        PtabBifInvocation(ptdep)
    }

    /// Appends a deleted element; the list is non-empty (`deleted.end` was tested).
    // Port of erts/emulator/beam/erl_ptab.c:644 (save_deleted_element), OTP-29.1.1.
    pub fn save_deleted_element(&mut self, deleted: PtabListDeleted) {
        let list = self.list();
        debug_assert!(!list.start.is_null() && !list.end.is_null());
        let ptdep = alloc_deleted_element(ErtsPTabDeletedElement {
            next: ptr::null_mut(),
            prev: list.end,
            ix: i32::try_from(deleted.index).expect("table index fits in int"),
            u: ErtsPTabDeletedElementU {
                element: DeletedElementData {
                    id: deleted.id,
                    inserted: deleted.started_interval,
                    deleted: deleted.deleted_interval,
                },
            },
        });
        set_next(list.end, ptdep.as_ptr());
        list.end = ptdep.as_ptr();
    }
}
