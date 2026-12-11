//! `ptab->list.data` of erl_ptab.h: the table's rwmtx and the deleted list it guards, and the
//! erts_alloc'd arrays of one list BIF invocation.
// Port of erts/emulator/beam/erl_ptab.h (ErtsPTab.list.data) and erl_ptab.c
// (ErtsPTabDeletedElement, save_deleted_element, cleanup_ptab_list_bif_data,
// ptab_list_bif_engine INITIALIZING / INSPECTING_DELETED), OTP-29.1.1.

use arinsal_alloc::ethread::{
    ErtsRwMtx, EthrRwMutexLived, EthrRwMutexOptions, EthrRwMutexReadGuard, EthrRwMutexType,
    EthrRwMutexWriteGuard,
};
use arinsal_alloc::typed::{
    ErtsAlcType, erts_alloc_enomem, erts_alloc_fnf, erts_free, erts_realloc,
};
use arinsal_term::Term;
use std::cell::UnsafeCell;
use std::pin::Pin;
use std::ptr::{self, NonNull};
use std::sync::atomic::AtomicU64;

impl crate::erl_ptab::ErtsPTab {
    /// Visit the occupied process slots under a single thread-progress delay.
    // Port of erts/emulator/beam/erl_ptab.c:1515 (erts_ptab_processes_next), OTP-29.1.1.
    #[inline(never)]
    pub(in crate::erl_process) fn with_slot_range_inner(
        &self,
        first: u32,
        limit: u32,
        max: Option<usize>,
        f: &mut impl FnMut(&crate::ProcRef),
    ) -> u32 {
        use arinsal_thr_progress::{LookupScope, erts_thr_progress_unmanaged_delay};
        use std::sync::atomic::Ordering;

        let delay = erts_thr_progress_unmanaged_delay();
        let invalid = self.ids.invalid_element();
        let limit = limit.min(self.ids.process_slot_count());
        let max = max.unwrap_or(usize::MAX);
        let mut pix = first.min(limit);
        let mut visited = 0;
        'scan: for chunk in self.ids.process_slot_chunks(pix) {
            for slot in chunk {
                if pix >= limit || visited >= max {
                    break 'scan;
                }
                let raw = slot.load(Ordering::Acquire);
                // `el != invalid_element` of ptab_list_bif_engine / erts_ptab_processes_next.
                if !raw.is_null() && raw != invalid {
                    let _lookup = LookupScope::enter();
                    // SAFETY: the table holds the element reference through the delay, or
                    // until the caller releases the write lock for a ptab list scan.
                    unsafe { crate::ProcRef::with_borrowed(raw, &mut *f) };
                    visited += 1;
                }
                pix += 1;
            }
        }
        drop(delay);
        pix
    }
}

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

/// `ptab->list.data.deleted`.
struct ErtsPTabDeletedList {
    start: *mut ErtsPTabDeletedElement,
    end: *mut ErtsPTabDeletedElement,
}

/// `erts_alloc(ERTS_ALC_T_PTAB_LIST_DEL, sizeof(ErtsPTabDeletedElement))`.
fn alloc_deleted_element() -> *mut ErtsPTabDeletedElement {
    let size = size_of::<ErtsPTabDeletedElement>();
    erts_alloc_fnf(ErtsAlcType::PTAB_LIST_DEL, size)
        .unwrap_or_else(|_| erts_alloc_enomem(ErtsAlcType::PTAB_LIST_DEL, size))
        .as_ptr()
        .cast()
}

/// `erts_free(ERTS_ALC_T_PTAB_LIST_DEL, ptdep)`.
///
/// # Safety
/// `ptdep` came from [`alloc_deleted_element`] and is linked from nowhere.
unsafe fn free_deleted_element(ptdep: *mut ErtsPTabDeletedElement) {
    erts_free(
        ErtsAlcType::PTAB_LIST_DEL,
        NonNull::new(ptdep.cast()).expect("deleted element is non-null"),
    );
}

/// A table element deleted while a list BIF invocation is in progress: the fields
/// `save_deleted_element` copies into its `ErtsPTabDeletedElement`.
#[derive(Clone, Copy, Debug)]
pub(crate) struct PtabListDeleted {
    /// Table index the element occupied.
    pub(crate) index: u32,
    /// Its identifier (`common.id`).
    pub(crate) id: Term,
    /// Table interval when this incarnation was inserted (`common.started_interval`).
    pub(crate) started_interval: u64,
    /// Table interval when it was deleted.
    pub(crate) deleted_interval: u64,
}

/// `ptab->list.data.rwmtx` and `ptab->list.data.deleted`: erts guards the deleted list with
/// this rwmtx alone (write lock to change it, any lock to test `deleted.end != NULL`).
pub(crate) struct PtabListData {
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
pub(crate) struct PtabBifInvocation(NonNull<ErtsPTabDeletedElement>);

// SAFETY: the node is linked into the table's deleted list and touched only under its rwmtx.
unsafe impl Send for PtabBifInvocation {}
// SAFETY: as for `Send`; the handle has no `&self` access to the node.
unsafe impl Sync for PtabBifInvocation {}

/// `erts_rwmtx_rlock(&ptab->list.data.rwmtx)` held; dropping it is `erts_rwmtx_runlock`.
#[must_use]
pub(crate) struct PtabListRead<'a> {
    deleted: &'a UnsafeCell<ErtsPTabDeletedList>,
    _guard: EthrRwMutexReadGuard<'a>,
}

/// `erts_rwmtx_rwlock(&ptab->list.data.rwmtx)` held; dropping it is `erts_rwmtx_rwunlock`.
#[must_use]
pub(crate) struct PtabListWrite<'a> {
    deleted: &'a UnsafeCell<ErtsPTabDeletedList>,
    _guard: EthrRwMutexWriteGuard<'a>,
}

impl PtabListData {
    /// `erts_rwmtx_init_opt` with `ERTS_RWMTX_TYPE_EXTREMELY_FREQUENT_READ` and
    /// `ERTS_RWMTX_LONG_LIVED`, and an empty deleted list.
    // Port of erts/emulator/beam/erl_ptab.c (erts_ptab_init_table), OTP-29.1.1.
    pub(crate) fn new() -> Self {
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
    pub(crate) fn interval(&self) -> &AtomicU64 {
        &self.interval
    }

    fn rwmtx(&self) -> Pin<&ErtsRwMtx> {
        // SAFETY: a ptab is created once into its `OnceLock` static (`erts_proc`, `erts_port`)
        // and never moved; its rwmtx is not locked before that.
        unsafe { Pin::new_unchecked(&self.rwmtx) }
    }

    /// `erts_rwmtx_rlock(&ptab->list.data.rwmtx)`.
    pub(crate) fn read(&self) -> PtabListRead<'_> {
        PtabListRead {
            _guard: self.rwmtx().read(),
            deleted: &self.deleted,
        }
    }

    /// `erts_rwmtx_rwlock(&ptab->list.data.rwmtx)`.
    pub(crate) fn write(&self) -> PtabListWrite<'_> {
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
    pub(crate) fn inspect_deleted(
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
        let mut free_list: *mut ErtsPTabDeletedElement = ptr::null_mut();
        let guard = self.write();
        // SAFETY: `guard` holds the rwmtx exclusively; every node linked from the list, and
        // this invocation's marker, is a live PTAB_LIST_DEL block that only this section
        // reads or changes.
        unsafe {
            let list = &mut *guard.deleted.get();
            let mut ptdep = bif_invocation;
            let invocation_interval = (*ptdep).u.bif_invocation.interval;
            if !(*ptdep).prev.is_null() {
                (*(*ptdep).prev).next = (*ptdep).next;
            } else {
                debug_assert!(list.start == ptdep);
                list.start = (*ptdep).next;
                if !list.start.is_null() && (*list.start).ix >= 0 {
                    free_list = list.start;
                    free_deleted = true;
                }
            }
            if !(*ptdep).next.is_null() {
                (*(*ptdep).next).prev = (*ptdep).prev;
            } else {
                list.end = (*ptdep).prev;
            }
            ptdep = (*ptdep).next;

            let mut i = 0;
            while reds < max_reds && !ptdep.is_null() {
                if (*ptdep).ix < 0 {
                    if free_deleted {
                        debug_assert!(!free_list.is_null() && !(*ptdep).prev.is_null());
                        (*(*ptdep).prev).next = ptr::null_mut(); // end of free_list
                        list.start = ptdep;
                        (*ptdep).prev = ptr::null_mut();
                        free_deleted = false;
                    }
                } else {
                    let element = (*ptdep).u.element;
                    let chunk_interval = chunk[(*ptdep).ix as usize / chunk_size as usize];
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
                ptdep = (*ptdep).next;
            }

            if free_deleted {
                debug_assert!(!free_list.is_null());
                list.start = ptdep;
                if ptdep.is_null() {
                    list.end = ptr::null_mut();
                } else {
                    debug_assert!(!(*ptdep).prev.is_null());
                    (*(*ptdep).prev).next = ptr::null_mut(); // end of free_list
                    (*ptdep).prev = ptr::null_mut();
                }
            }

            if ptdep.is_null() {
                // Done.
                (*bif_invocation).next = free_list;
                free_list = bif_invocation;
                *invocation = None;
            } else {
                // Link in bif_invocation again where we left off.
                (*bif_invocation).prev = (*ptdep).prev;
                (*bif_invocation).next = ptdep;
                (*ptdep).prev = bif_invocation;
                if !(*bif_invocation).prev.is_null() {
                    (*(*bif_invocation).prev).next = bif_invocation;
                } else {
                    debug_assert!(list.start == ptdep);
                    list.start = bif_invocation;
                }
            }
        }
        drop(guard);
        // The free_list is unlinked from the table: erts frees it after releasing the table
        // lock, since free() is not for free.
        while !free_list.is_null() {
            let ptdep = free_list;
            // SAFETY: `ptdep` is a node of the private free list built above.
            unsafe {
                free_list = (*ptdep).next;
                free_deleted_element(ptdep);
            }
        }
        reds
    }

    /// `cleanup_ptab_list_bif_data` for an invocation that still owns its marker.
    // Port of erts/emulator/beam/erl_ptab.c:821-871 (cleanup_ptab_list_bif_data), OTP-29.1.1.
    pub(crate) fn cleanup_bif_invocation(&self, invocation: PtabBifInvocation) {
        let guard = self.write();
        // SAFETY: `guard` holds the rwmtx exclusively; `invocation` is linked into the list and
        // every node reached from it is a live PTAB_LIST_DEL block.
        unsafe {
            let list = &mut *guard.deleted.get();
            let mut ptdep = invocation.0.as_ptr();
            if !(*ptdep).prev.is_null() {
                // Only remove this bif invocation when we have preceding invocations.
                (*(*ptdep).prev).next = (*ptdep).next;
                if !(*ptdep).next.is_null() {
                    (*(*ptdep).next).prev = (*ptdep).prev;
                } else {
                    list.end = (*ptdep).prev;
                }
                free_deleted_element(ptdep);
            } else {
                // Free all elements until next bif invocation is found.
                debug_assert!(list.start == ptdep);
                loop {
                    let fptdep = ptdep;
                    ptdep = (*ptdep).next;
                    free_deleted_element(fptdep);
                    if ptdep.is_null() || (*ptdep).ix < 0 {
                        break;
                    }
                }
                list.start = ptdep;
                if !ptdep.is_null() {
                    (*ptdep).prev = ptr::null_mut();
                } else {
                    list.end = ptr::null_mut();
                }
            }
        }
    }
}

impl PtabListRead<'_> {
    /// `ptab->list.data.deleted.end != NULL`: a list BIF invocation is in progress.
    pub(crate) fn has_deleted_end(&self) -> bool {
        // SAFETY: `_guard` holds the rwmtx shared; no writer runs.
        unsafe { !(*self.deleted.get()).end.is_null() }
    }
}

impl PtabListWrite<'_> {
    /// `ptab->list.data.deleted.end != NULL`.
    pub(crate) fn has_deleted_end(&self) -> bool {
        // SAFETY: `_guard` holds the rwmtx exclusively.
        unsafe { !(*self.deleted.get()).end.is_null() }
    }

    /// Appends this invocation's marker, `ix = -1` at `interval`, to the deleted list.
    // Port of erts/emulator/beam/erl_ptab.c:923-950 (ptab_list_bif_engine, INITIALIZING),
    // OTP-29.1.1.
    pub(crate) fn insert_bif_invocation(&mut self, interval: u64) -> PtabBifInvocation {
        let ptdep = alloc_deleted_element();
        // SAFETY: `_guard` holds the rwmtx exclusively; `ptdep` is a fresh block of the node's
        // size, written in full before it is linked.
        unsafe {
            let list = &mut *self.deleted.get();
            ptdep.write(ErtsPTabDeletedElement {
                next: ptr::null_mut(),
                prev: list.end,
                ix: -1,
                u: ErtsPTabDeletedElementU {
                    bif_invocation: BifInvocationData { interval },
                },
            });
            if !list.end.is_null() {
                (*list.end).next = ptdep;
            } else {
                list.start = ptdep;
            }
            list.end = ptdep;
            PtabBifInvocation(NonNull::new_unchecked(ptdep))
        }
    }

    /// Appends a deleted element; the list is non-empty (`deleted.end` was tested).
    // Port of erts/emulator/beam/erl_ptab.c:644 (save_deleted_element), OTP-29.1.1.
    pub(crate) fn save_deleted_element(&mut self, deleted: PtabListDeleted) {
        let ptdep = alloc_deleted_element();
        // SAFETY: `_guard` holds the rwmtx exclusively; `ptdep` is a fresh block of the node's
        // size, written in full before it is linked after the non-null `end`.
        unsafe {
            let list = &mut *self.deleted.get();
            debug_assert!(!list.start.is_null() && !list.end.is_null());
            ptdep.write(ErtsPTabDeletedElement {
                next: ptr::null_mut(),
                prev: list.end,
                ix: deleted.index as i32,
                u: ErtsPTabDeletedElementU {
                    element: DeletedElementData {
                        id: deleted.id,
                        inserted: deleted.started_interval,
                        deleted: deleted.deleted_interval,
                    },
                },
            });
            (*list.end).next = ptdep;
            list.end = ptdep;
        }
    }
}

/// An `erts_alloc`'d array of a list BIF invocation: `ptlbdp->pid`
/// (`ERTS_ALC_T_PTAB_LIST_PIDS`) or `ptlbdp->chunk` (`ERTS_ALC_T_PTAB_LIST_CNKI`). Its size
/// is fixed at allocation (`pid_sz`); only [`PtabListArray::shrink`] (`erts_realloc`) changes it.
pub(crate) struct PtabListArray<E: Copy> {
    ptr: NonNull<E>,
    len: usize,
    size: usize,
    alloc_type: ErtsAlcType,
}

// SAFETY: the array owns its block; `E` values are plain words.
unsafe impl<E: Copy + Send> Send for PtabListArray<E> {}
// SAFETY: `&self` gives only shared reads.
unsafe impl<E: Copy + Sync> Sync for PtabListArray<E> {}

impl<E: Copy> PtabListArray<E> {
    /// `erts_alloc(alloc_type, sizeof(E) * size)`, empty.
    pub(crate) fn new(alloc_type: ErtsAlcType, size: usize) -> Self {
        let bytes = size_of::<E>() * size;
        let ptr = erts_alloc_fnf(alloc_type, bytes)
            .unwrap_or_else(|_| erts_alloc_enomem(alloc_type, bytes))
            .cast();
        Self {
            ptr,
            len: 0,
            size,
            alloc_type,
        }
    }

    /// `erts_alloc(alloc_type, sizeof(E) * size)` with every entry `value`.
    pub(crate) fn filled(alloc_type: ErtsAlcType, size: usize, value: E) -> Self {
        let mut array = Self::new(alloc_type, size);
        for _ in 0..size {
            array.push(value);
        }
        array
    }

    /// `array[len++] = value`; `len < size` (erts: `ERTS_PTAB_LIST_ASSERT(pid_ix <= pid_sz)`).
    pub(crate) fn push(&mut self, value: E) {
        assert!(self.len < self.size, "ptab list array overflow");
        // SAFETY: `len < size` entries fit in the block.
        unsafe { self.ptr.as_ptr().add(self.len).write(value) };
        self.len += 1;
    }

    pub(crate) fn len(&self) -> usize {
        self.len
    }

    pub(crate) fn as_slice(&self) -> &[E] {
        // SAFETY: the first `len` entries are written.
        unsafe { std::slice::from_raw_parts(self.ptr.as_ptr(), self.len) }
    }

    pub(crate) fn as_mut_slice(&mut self) -> &mut [E] {
        // SAFETY: the first `len` entries are written; `&mut self` is exclusive.
        unsafe { std::slice::from_raw_parts_mut(self.ptr.as_ptr(), self.len) }
    }

    /// `pid_sz = len; erts_realloc(alloc_type, array, sizeof(E) * pid_sz)` after the entries
    /// above `len` are consumed.
    pub(crate) fn shrink(&mut self, len: usize) {
        debug_assert!(len <= self.len);
        let old = size_of::<E>() * self.size;
        let new = size_of::<E>() * len;
        self.ptr = erts_realloc(self.alloc_type, self.ptr.cast(), old, new)
            .unwrap_or_else(|_| erts_alloc_enomem(self.alloc_type, new))
            .cast();
        self.len = len;
        self.size = len;
    }
}

impl<E: Copy> Drop for PtabListArray<E> {
    fn drop(&mut self) {
        erts_free(self.alloc_type, self.ptr.cast());
    }
}
