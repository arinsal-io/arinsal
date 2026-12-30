//! Port of erts/emulator/beam/erl_db_hash.c and erl_db_hash.h, OTP-29.1.1.

use crate::db::HashDbTerm;
use crate::db::db_alloc::{
    erts_db_alc_mem_update, erts_db_alloc, erts_db_free, erts_schedule_db_free,
};
use crate::db::dbterm::raw_lockless::{HashWriter, ResizeGuard, RowCursor, take_chain};
use crate::db::ets_rwmtx_spin_count;
use crate::db::flxctr::FlxCtr;
use crate::db::hash::{HashBucket, HashNode, HashStorage};
use arinsal_alloc::ethread::{
    ErtsRwMtx, EthrRwMutexOptions, EthrRwMutexReadGuard, EthrRwMutexType, EthrRwMutexWriteGuard,
};
use arinsal_alloc::typed::{ErtsAlcType, erts_free};
use arinsal_term::Term;
use arinsal_thr_progress::ErtsThrPrgrLaterOp;
use std::cell::UnsafeCell;
use std::marker::PhantomPinned;
use std::mem::size_of;
use std::pin::Pin;
use std::ptr::{self, NonNull};
use std::sync::atomic::{AtomicIsize, AtomicPtr, AtomicUsize, Ordering};

pub(in crate::db) const FIRST_SEGSZ: usize = 256;
pub(in crate::db) const EXT_SEGSZ: usize = 2048;
const NSEG_1: usize = 1;
const NSEG_2: usize = 256;
const NSEG_INC: usize = 128;

type Segment = UnsafeCell<HashBucket>;

/// An entry of the segment directory. Lookups without a lock load it, so a new segment is stored
/// with release: one that was in the directory at the same index before may still be looked for.
type SegmentEntry = AtomicPtr<Segment>;

/// The inline tuple of a live, uncompressed hash record.
// Port of erts/emulator/beam/erl_db_util.c:6196 (db_match_dbterm_uncompressed), OTP-29.1.1.
#[inline(always)]
pub(in crate::db) fn uncompressed_dbterm_tuple(row: &HashNode) -> Term {
    let tpl = ptr::from_ref(&row.data).wrapping_add(1);
    // SAFETY: an uncompressed HashDbTerm always stores the tuple at DbTerm.tpl. The caller
    // holds the table or bucket lock through matching and any result copy.
    unsafe { Term::from_raw_bits(tpl as u64 | 2) }
}

// Port of erl_db_hash.c (struct ext_segtab, SIZEOF_EXT_SEGTAB), OTP-29.1.1.
#[repr(C)]
struct ExtSegtab {
    later_op: ErtsThrPrgrLaterOp,
    /// The segment table to restore when the table shrinks below this one.
    prev_segtab: *mut SegmentEntry,
    prev_nsegs: usize,
    nsegs: usize,
    segtab: [SegmentEntry; 0],
}

/// `ErtsContainerStruct(segtab, struct ext_segtab, segtab)`.
fn ext_segtab_of(segtab: *mut SegmentEntry) -> *mut ExtSegtab {
    segtab
        .wrapping_byte_sub(std::mem::offset_of!(ExtSegtab, segtab))
        .cast()
}

/// `SIZEOF_EXT_SEGTAB(nsegs)`.
// Port of erts/emulator/beam/erl_db_hash.c (SIZEOF_EXT_SEGTAB), OTP-29.1.1.
fn sizeof_ext_segtab(nsegs: usize) -> usize {
    std::mem::offset_of!(ExtSegtab, segtab) + nsegs * size_of::<SegmentEntry>()
}

/// `SIZEOF_SEGMENT(nslots)`: one bucket pointer per slot.
// Port of erts/emulator/beam/erl_db_hash.c (SIZEOF_SEGMENT), OTP-29.1.1.
const fn sizeof_segment(nslots: usize) -> usize {
    nslots * size_of::<Segment>()
}

/// Words in the extended hash segment directory header before its pointer array.
// Port of erts/emulator/beam/erl_db_hash.c (erts_ets_hash_sizeof_ext_segtab), OTP-29.1.1.
pub(crate) const fn erts_ets_hash_sizeof_ext_segtab() -> usize {
    std::mem::offset_of!(ExtSegtab, segtab).div_ceil(size_of::<usize>())
}

fn segment_index(slot: usize) -> usize {
    (slot + EXT_SEGSZ - FIRST_SEGSZ) / EXT_SEGSZ
}

// Port of erts/emulator/beam/erl_db_hash.c (db_create_hash, alloc_seg: the segment allocation
// and `sys_memset`), OTP-29.1.1.
fn allocate_segment(counters: &FlxCtr, slots: usize) -> *mut Segment {
    const { assert!(size_of::<Segment>() == size_of::<u64>()) };
    let allocation = erts_db_alloc(ErtsAlcType::DB_SEG, counters, sizeof_segment(slots))
        .cast::<Segment>()
        .as_ptr();
    for index in 0..slots {
        // SAFETY: each index is an uninitialized bucket in this allocation.
        unsafe {
            allocation
                .add(index)
                .write(UnsafeCell::new(HashBucket::default()))
        };
    }
    allocation
}

/// `erts_db_free(ERTS_ALC_T_DB_SEG, tb, segp, SIZEOF_SEGMENT(seg_sz))` of an unlinked segment.
// Port of erts/emulator/beam/erl_db_hash.c (dealloc_seg), OTP-29.1.1.
fn free_segment(counters: &FlxCtr, segment: *mut Segment, slots: usize) {
    erts_db_alc_mem_update(counters, sizeof_segment(slots), 0);
    free_segment_nt(segment, slots);
}

/// `erts_free(ERTS_ALC_T_DB_SEG, segp)` of a segment whose table counter is going away.
pub(in crate::db) fn free_segment_nt(segment: *mut Segment, slots: usize) {
    // SAFETY: this unlinked segment owns exactly `slots` initialized buckets and is unreachable
    // to readers.
    unsafe {
        ptr::slice_from_raw_parts_mut(segment, slots).drop_in_place();
        erts_free(ErtsAlcType::DB_SEG, NonNull::new_unchecked(segment.cast()));
    }
}

// Port of erl_db_hash.c (dealloc_ext_segtab), OTP-29.1.1.
fn dealloc_ext_segtab(data: *mut ()) {
    // SAFETY: the only owners to call this callback unlink the extended table and exclude readers
    // by holding the table write lock or waiting for a thread-progress interval. The table counter
    // was updated by `erts_schedule_db_free`.
    unsafe { erts_free(ErtsAlcType::DB_SEG, NonNull::new_unchecked(data.cast())) };
}

/// `DbTableHash.segtab`, `first_segtab` and `nsegs`: `segtab` points at `first_segtab` or at the
/// array of the current `ext_segtab`.
///
/// Lookups without a lock load these words while the owner of the table lock has them, and the
/// `HashStorage` around them, borrowed mutably: `PhantomPinned`, as in `DbTerm`.
// Port of erts/emulator/beam/erl_db_hash.h (DbTableHash), OTP-29.1.1.
#[repr(C)]
pub(in crate::db) struct Segtab {
    segtab: AtomicPtr<SegmentEntry>,
    first_segtab: [SegmentEntry; NSEG_1],
    /// Protected by `is_resizing` or the table write lock.
    nsegs: AtomicUsize,
    shared: PhantomPinned,
}

// SAFETY: the table owns all its segments and moving their pointers leaves the buckets live.
unsafe impl Send for Segtab {}
// SAFETY: readers and writers access bucket heads under their hash lock or exclusively under
// the table lock. Only the resizing thread publishes or removes directory entries.
unsafe impl Sync for Segtab {}

impl Segtab {
    /// The `DbTableHash` segment members as allocated: no segment until `db_create_hash`.
    pub(in crate::db) fn new() -> Self {
        Self {
            segtab: AtomicPtr::new(ptr::null_mut()),
            first_segtab: [const { AtomicPtr::new(ptr::null_mut()) }; NSEG_1],
            nsegs: AtomicUsize::new(NSEG_1),
            shared: PhantomPinned,
        }
    }

    /// `SET_SEGTAB(tb, tb->first_segtab)` and the first segment's `erts_db_alloc`, in the
    /// allocated table; the table never moves again.
    // Port of erts/emulator/beam/erl_db_hash.c (db_create_hash), OTP-29.1.1.
    pub(in crate::db) fn init_in_place(&mut self, counters: &FlxCtr) {
        let first = self.first_segtab.as_mut_ptr();
        self.segtab.store(first, Ordering::Release);
        self.first_segtab[0].store(allocate_segment(counters, FIRST_SEGSZ), Ordering::Release);
    }

    // Port of erl_db_hash.c (SEGTAB, SLOT_IX_TO_SEG_IX, BUCKET), OTP-29.1.1.
    #[inline(always)]
    fn bucket_ptr(&self, slot: usize) -> *mut HashBucket {
        let segtab = self.segtab.load(Ordering::Acquire);
        // SAFETY: callers access an allocated slot under its lock. An old extended directory
        // remains allocated until every managed thread using that directory reaches progress.
        unsafe {
            (*segtab.add(segment_index(slot)))
                .load(Ordering::Relaxed)
                .add(slot & (EXT_SEGSZ - 1))
                .cast()
        }
    }

    /// Read a bucket while the corresponding hash lock or the table lock is held.
    #[inline(always)]
    pub(in crate::db) fn bucket<'a>(
        &'a self,
        slot: usize,
        lock: &'a HashReadLock<'_>,
    ) -> &'a HashBucket {
        debug_assert!(lock.covers(slot));
        // SAFETY: the matching bucket read lock, or the coarse table lock, excludes mutators.
        unsafe { &*self.bucket_ptr(slot) }
    }

    /// The first row of a bucket for a lookup that holds no lock. `consistent` tells whether the
    /// array that `slot` was computed for is still the current one.
    #[inline(always)]
    pub(in crate::db) fn bucket_lockless(
        &self,
        slot: usize,
        consistent: impl Fn() -> bool,
    ) -> Option<RowCursor> {
        let segtab = self.segtab.load(Ordering::Acquire);
        if !consistent() {
            return None;
        }
        // SAFETY: `slot` was active in this directory. The caller stays on a normal scheduler, so
        // the directory and its segments stay allocated; `free_seg` can only clear the first
        // entry, which is loaded as the word it is.
        unsafe {
            let segment = (*segtab.add(segment_index(slot))).load(Ordering::Acquire);
            if segment.is_null() {
                return None;
            }
            let bucket = (*segment.add(slot & (EXT_SEGSZ - 1))).get();
            Some(RowCursor::first(&raw const (*bucket).head))
        }
    }

    /// Mutate a bucket while its hash write lock is held.
    #[inline(always)]
    pub(in crate::db) fn bucket_mut<'a>(
        &'a self,
        slot: usize,
        lock: &'a mut HashWriteLock<'_>,
    ) -> &'a mut HashBucket {
        debug_assert!(lock.covers(slot));
        // SAFETY: the mutable borrow of the matching write lock excludes other users of the bucket.
        unsafe { &mut *self.bucket_ptr(slot) }
    }

    /// Access two distinct buckets from one hash split or join.
    #[inline(always)]
    pub(in crate::db) fn bucket_pair_mut<'a>(
        &'a self,
        first: usize,
        second: usize,
        lock: &'a mut HashWriteLock<'_>,
    ) -> (&'a mut HashBucket, &'a mut HashBucket) {
        debug_assert!(first != second && lock.covers(first) && lock.covers(second));
        // SAFETY: the one write lock covers both buckets and the two indexes name different cells.
        unsafe { (&mut *self.bucket_ptr(first), &mut *self.bucket_ptr(second)) }
    }

    /// Access a bucket under the exclusive table lock.
    #[inline(always)]
    pub(in crate::db) fn bucket_exclusive(&mut self, slot: usize) -> &mut HashBucket {
        // SAFETY: the caller has exclusive access to this directory.
        unsafe { &mut *self.bucket_ptr(slot) }
    }

    /// Access distinct buckets while the table itself is exclusively locked.
    #[inline(always)]
    pub(in crate::db) fn bucket_pair_exclusive(
        &mut self,
        first: usize,
        second: usize,
    ) -> (&mut HashBucket, &mut HashBucket) {
        debug_assert_ne!(first, second);
        // SAFETY: the exclusive caller holds both different cells.
        unsafe { (&mut *self.bucket_ptr(first), &mut *self.bucket_ptr(second)) }
    }

    /// Add the segment at `nslots` with the table write lock held.
    pub(in crate::db) fn alloc_seg(&mut self, counters: &FlxCtr, nslots: usize) {
        // SAFETY: the exclusive reference excludes every competing resize and bucket access.
        unsafe { self.alloc_seg_raw(counters, nslots) };
    }

    /// Add the segment at `nslots` while the sole resizer holds `is_resizing`.
    pub(in crate::db) fn alloc_seg_resizing(
        &self,
        counters: &FlxCtr,
        nslots: usize,
        _resize: &ResizeGuard<'_>,
    ) {
        // SAFETY: only the resizer can publish a directory and the new slot indexes cannot be
        // observed by bucket readers until the owner publishes nactive.
        unsafe { self.alloc_seg_raw(counters, nslots) };
    }

    // Port of erl_db_hash.c (alloc_ext_segtab, alloc_seg), OTP-29.1.1.
    unsafe fn alloc_seg_raw(&self, counters: &FlxCtr, nslots: usize) {
        let index = segment_index(nslots);
        let mut segtab = self.segtab.load(Ordering::Relaxed);
        let nsegs = self.nsegs.load(Ordering::Relaxed);
        if index == nsegs {
            let count = if nsegs == NSEG_1 {
                NSEG_2
            } else {
                nsegs + NSEG_INC
            };
            let est = erts_db_alloc(ErtsAlcType::DB_SEG, counters, sizeof_ext_segtab(count))
                .cast::<ExtSegtab>()
                .as_ptr();
            // SAFETY: the allocation holds a header plus count pointer words. The old directory
            // remains available to readers under prev_segtab while this directory is published.
            unsafe {
                est.write(ExtSegtab {
                    later_op: ErtsThrPrgrLaterOp::new(),
                    prev_segtab: segtab,
                    prev_nsegs: nsegs,
                    nsegs: count,
                    segtab: [],
                });
                let entries = ptr::addr_of_mut!((*est).segtab).cast::<SegmentEntry>();
                ptr::copy_nonoverlapping(segtab, entries, nsegs);
                entries.add(nsegs).write_bytes(0, count - nsegs);
                segtab = entries;
            }
            self.segtab.store(segtab, Ordering::Release);
            self.nsegs.store(count, Ordering::Relaxed);
        }
        // SAFETY: index is now within the live directory. The new bucket range is invisible to
        // readers until nactive includes it.
        unsafe {
            (*segtab.add(index)).store(allocate_segment(counters, EXT_SEGSZ), Ordering::Release);
        }
    }

    /// Unlink the top segment with the table write lock held.
    pub(in crate::db) fn remove_seg(&mut self, nslots: usize) -> RemovedSegment {
        // SAFETY: there are no live directory users under the exclusive borrow.
        unsafe { self.remove_seg_raw(nslots) }
    }

    // Port of erts/emulator/beam/erl_db_hash.c (free_seg), OTP-29.1.1.
    pub(in crate::db) fn free_seg(
        &mut self,
        nslots: usize,
        nactive: usize,
        counters: HashWriter<'_>,
    ) -> (usize, isize) {
        let (segment, slots) = if nslots == FIRST_SEGSZ {
            let segment = self.first_segtab[0].swap(ptr::null_mut(), Ordering::Relaxed);
            (
                RemovedSegment {
                    segment,
                    retired: ptr::null_mut(),
                },
                FIRST_SEGSZ,
            )
        } else {
            (self.remove_seg(nslots), EXT_SEGSZ)
        };
        let mask = EXT_SEGSZ - 1;
        let (active, last) = if slots == FIRST_SEGSZ {
            (FIRST_SEGSZ, FIRST_SEGSZ - 1)
        } else if nactive < nslots {
            // BUCKET indexes by the absolute slot, so a partially active segment can wrap.
            ((nactive - FIRST_SEGSZ) & mask, (nactive - 1) & mask)
        } else {
            (EXT_SEGSZ, mask)
        };
        let mut records = 0;
        // SAFETY: the unlinked segment and all its buckets are exclusively owned here.
        let buckets = unsafe { std::slice::from_raw_parts_mut(segment.segment, slots) };
        for offset in 0..active {
            let index = last.wrapping_sub(offset) & mask;
            let mut row = take_chain(&mut buckets[index].get_mut().head);
            while let Some(mut object) = row {
                row = take_chain(&mut object.prefix.next);
                counters.free_unlinked(object);
                records += 1;
            }
        }
        segment.dealloc_slots(counters, false, slots);
        (slots, records)
    }

    /// Unlink the top segment after its last active bucket has been removed under its hash lock.
    pub(in crate::db) fn remove_seg_resizing(
        &self,
        nslots: usize,
        _resize: &ResizeGuard<'_>,
    ) -> RemovedSegment {
        // SAFETY: the resizer owns directory publication and the removed buckets are inactive.
        unsafe { self.remove_seg_raw(nslots) }
    }

    // Port of erl_db_hash.c (remove_seg), OTP-29.1.1.
    unsafe fn remove_seg_raw(&self, nslots: usize) -> RemovedSegment {
        let index = segment_index(nslots) - 1;
        let segtab = self.segtab.load(Ordering::Relaxed);
        // SAFETY: this is the allocated top segment in the current directory.
        let segment = unsafe { (*segtab.add(index)).load(Ordering::Relaxed) };
        let mut retired = ptr::null_mut();
        if self.nsegs.load(Ordering::Relaxed) > NSEG_1 {
            let est = ext_segtab_of(segtab);
            // SAFETY: the active extended directory header is live while resizing.
            let (previous, count) = unsafe { ((*est).prev_segtab, (*est).prev_nsegs) };
            if index == count {
                self.segtab.store(previous, Ordering::Release);
                self.nsegs.store(count, Ordering::Relaxed);
                retired = est;
            }
        }
        RemovedSegment { segment, retired }
    }
}

impl Drop for Segtab {
    fn drop(&mut self) {
        debug_assert_eq!(*self.nsegs.get_mut(), NSEG_1);
        // `free_seg` released the first segment unless the table is freed at emulator exit.
        let first = *self.first_segtab[0].get_mut();
        if !first.is_null() {
            free_segment_nt(first, FIRST_SEGSZ);
        }
    }
}

/// `dealloc_seg_ops`: the unlinked upper segment and its retired directory, if any.
pub(in crate::db) struct RemovedSegment {
    segment: *mut Segment,
    retired: *mut ExtSegtab,
}

impl RemovedSegment {
    /// Release a segment once bucket locks are released, retiring the directory at thread progress.
    // Port of erl_db_hash.c (dealloc_seg), OTP-29.1.1.
    pub(in crate::db) fn dealloc(self, counters: HashWriter<'_>, concurrent: bool) {
        self.dealloc_slots(counters, concurrent, EXT_SEGSZ);
    }

    fn dealloc_slots(self, counters: HashWriter<'_>, concurrent: bool, slots: usize) {
        if let Some(est) = NonNull::new(self.retired) {
            // SAFETY: the header has been unlinked; only old readers use it until the later op
            // frees it, and the embedded later-op node is not queued elsewhere.
            let (op, bytes) = unsafe {
                (
                    &raw mut (*est.as_ptr()).later_op,
                    sizeof_ext_segtab((*est.as_ptr()).nsegs),
                )
            };
            if concurrent || counters.concurrent() {
                erts_schedule_db_free(&counters, dealloc_ext_segtab, est.cast(), op, bytes);
            } else {
                erts_db_free(ErtsAlcType::DB_SEG, &counters, est.cast(), bytes);
            }
        }
        if counters.concurrent() {
            counters.retire_segment(self.segment, slots, sizeof_segment(slots));
        } else {
            free_segment(&counters, self.segment, slots);
        }
    }
}

pub(in crate::db) const NLOCKS_WITH_ITEM_COUNTERS: usize = 64;
/// `LCK_AUTO_DEFAULT_NUMBER_OF_LOCKS` (`LCK_AUTO_MIN_LOCKS`).
pub(in crate::db) const LCK_AUTO_DEFAULT_NUMBER_OF_LOCKS: usize = NLOCKS_WITH_ITEM_COUNTERS;
/// `DB_HASH_LOCK_CNT` of erl_db_hash.h.
pub(in crate::db) const DB_HASH_LOCK_CNT: usize = 64;
pub(in crate::db) const LCK_AUTO_MAX_LOCKS: usize = 8192;
const LCK_AUTO_MAX_LOCKS_FREQ_READ_RW_LOCKS: usize = 128;
const LCK_AUTO_CONTENDED_STAT_CONTRIB: isize = 100;
const LCK_AUTO_UNCONTENDED_STAT_CONTRIB: isize = -1;
const LCK_AUTO_GROW_LIMIT: isize = 1000;
const LCK_AUTO_SHRINK_LIMIT: isize = -10_000_000;

pub(in crate::db) const RESIZE_NORMAL: usize = 0;
pub(in crate::db) const RESIZE_GROW: usize = 1;
pub(in crate::db) const RESIZE_SHRINK: usize = 2;

// Port of erts/emulator/beam/erl_db_hash.h (DbTableHashLockAndCounter), OTP-29.1.1.
#[repr(C)]
struct HashLockAndCounter {
    nitems: AtomicIsize,
    lck_stat: AtomicIsize,
    lock: ErtsRwMtx,
}

impl HashLockAndCounter {
    // Port of erl_db_hash.c (db_create_hash, db_hash_adapt_number_of_locks: the
    // `erts_rwmtx_init_opt` of a slot lock), OTP-29.1.1.
    fn init_lock(frequent_read: bool) -> ErtsRwMtx {
        let mut options = EthrRwMutexOptions::default();
        if frequent_read {
            options.kind = EthrRwMutexType::FrequentRead;
        }
        options.main_spincount = ets_rwmtx_spin_count();
        ErtsRwMtx::with_options(options)
    }

    /// The lock inside its array slot, which never moves while the table lives.
    #[inline(always)]
    fn pinned(&self) -> Pin<&ErtsRwMtx> {
        // SAFETY: the slot lives in the table's lock array until `free`.
        unsafe { Pin::new_unchecked(&self.lock) }
    }
}

// Port of erl_db_hash.c (wlock_after_failed_trylock), OTP-29.1.1.
fn wlock_after_failed_trylock<'a>(
    entry: &'a HashLockAndCounter,
    count: usize,
    state: &AtomicUsize,
    fixed: impl FnOnce() -> bool,
) -> EthrRwMutexWriteGuard<'a> {
    let guard = entry.pinned().write();
    let stat = entry.lck_stat.load(Ordering::Relaxed) + LCK_AUTO_CONTENDED_STAT_CONTRIB;
    entry.lck_stat.store(stat, Ordering::Relaxed);
    if stat > LCK_AUTO_GROW_LIMIT && !fixed() {
        if count < LCK_AUTO_MAX_LOCKS && state.load(Ordering::Relaxed) == RESIZE_NORMAL {
            state.store(RESIZE_GROW, Ordering::Relaxed);
        } else {
            entry.lck_stat.store(0, Ordering::Relaxed);
        }
    }
    guard
}

const LOCK_SLOT_SIZE: usize = size_of::<HashLockAndCounter>().next_multiple_of(64);

// Port of erl_db_hash.h (DbTableHashFineLockSlot), OTP-29.1.1.
#[repr(C)]
struct FineLockSlot {
    entry: HashLockAndCounter,
    padding: [u8; LOCK_SLOT_SIZE - size_of::<HashLockAndCounter>()],
}

/// `DbTableHash.locks` and `nlocks`. Coarse tables have no lock array and a traversal step of 1.
pub(in crate::db) struct HashLocks {
    count: usize,
    slots: Option<NonNull<FineLockSlot>>,
}

// SAFETY: the table owns the array; moving the pointer does not move its locks.
unsafe impl Send for HashLocks {}
// SAFETY: shared access to the live array uses its locks and atomic counters. Array replacement
// requires exclusive access.
unsafe impl Sync for HashLocks {}

impl HashLocks {
    // Port of erts/emulator/beam/erl_db_hash.c (db_create_hash, db_hash_adapt_number_of_locks:
    // the lock array's `erts_db_alloc` and the `erts_rwmtx_size` of every lock), OTP-29.1.1.
    fn allocate(
        counters: &FlxCtr,
        count: usize,
        frequent_read: bool,
        nitems: impl Fn(usize) -> isize,
    ) -> Self {
        let slots = erts_db_alloc(ErtsAlcType::DB_SEG, counters, count * LOCK_SLOT_SIZE)
            .cast::<FineLockSlot>();
        for index in 0..count {
            // SAFETY: this allocation has count uninitialized slots with machine-word alignment.
            unsafe {
                slots.as_ptr().add(index).write(FineLockSlot {
                    entry: HashLockAndCounter {
                        lock: HashLockAndCounter::init_lock(frequent_read),
                        nitems: AtomicIsize::new(nitems(index)),
                        lck_stat: AtomicIsize::new(0),
                    },
                    padding: [0; LOCK_SLOT_SIZE - size_of::<HashLockAndCounter>()],
                });
                erts_db_alc_mem_update(
                    counters,
                    0,
                    (*slots.as_ptr().add(index)).entry.lock.reader_array_size(),
                );
            };
        }
        Self {
            count,
            slots: Some(slots),
        }
    }

    #[inline(always)]
    fn entries(&self, slots: NonNull<FineLockSlot>) -> &[FineLockSlot] {
        // SAFETY: the block is aligned for FineLockSlot and owns count initialized slots.
        unsafe { std::slice::from_raw_parts(slots.as_ptr(), self.count) }
    }

    /// Allocate the initial hash lock array.
    pub(in crate::db) fn new(counters: &FlxCtr, count: usize, frequent_read: bool) -> Self {
        if count == 1 {
            Self { count, slots: None }
        } else {
            Self::allocate(counters, count, frequent_read, |_| 0)
        }
    }

    /// The locks of a coarse table (`tb->nlocks = 1; tb->locks = NULL`).
    pub(in crate::db) const fn none() -> Self {
        Self {
            count: 1,
            slots: None,
        }
    }

    /// The `erts_rwmtx_size` of every lock and the `erts_db_free` of the array. `tb->nlocks` stays:
    /// `db_create_hash` makes a table whose objects were all deleted with as many locks again.
    // Port of erts/emulator/beam/erl_db_hash.c (db_free_table_continue_hash,
    // db_hash_adapt_number_of_locks), OTP-29.1.1.
    pub(in crate::db) fn free(&mut self, counters: &FlxCtr) {
        if let Some(slots) = self.slots.take() {
            let entries = self.entries(slots);
            for entry in entries {
                erts_db_alc_mem_update(counters, entry.entry.lock.reader_array_size(), 0);
            }
            erts_db_alc_mem_update(counters, self.count * LOCK_SLOT_SIZE, 0);
            Self::free_array(slots, self.count);
        }
    }

    fn free_array(slots: NonNull<FineLockSlot>, count: usize) {
        // SAFETY: the array owns its count initialized slots; the caller excludes every lock user.
        unsafe {
            ptr::slice_from_raw_parts_mut(slots.as_ptr(), count).drop_in_place();
            erts_free(ErtsAlcType::DB_SEG, slots.cast());
        }
    }

    /// Traversal step and number of buckets sharing a lock modulo the slot index.
    #[inline(always)]
    pub(in crate::db) fn count(&self) -> usize {
        self.count
    }

    /// The estimate counter for a hash. OTP keeps all estimates in the first 64 locks.
    #[inline(always)]
    pub(in crate::db) fn nitems(&self, hash: usize) -> Option<&AtomicIsize> {
        self.slots.map(|slots| {
            &self.entries(slots)[hash % NLOCKS_WITH_ITEM_COUNTERS]
                .entry
                .nitems
        })
    }

    // Port of erts/emulator/beam/erl_db_hash.c (get_nitems_from_locks_or_counter), OTP-29.1.1.
    pub(in crate::db) fn count_items(&self) -> isize {
        let slots = self.entries(self.slots.expect("decentralized hash counters"));
        slots[..NLOCKS_WITH_ITEM_COUNTERS]
            .iter()
            .map(|slot| slot.entry.nitems.load(Ordering::Relaxed))
            .fold(0, isize::wrapping_add)
    }

    /// Clear all lock statistics under the exclusive table lock.
    pub(in crate::db) fn reset_stats(&mut self) {
        if let Some(slots) = self.slots {
            for slot in self.entries(slots) {
                slot.entry.lck_stat.store(0, Ordering::Relaxed);
            }
        }
    }

    /// Replace locks without changing the directory. The first 64 item counters remain in place.
    // Port of erl_db_hash.c (db_hash_adapt_number_of_locks), OTP-29.1.1.
    pub(in crate::db) fn replace(
        &mut self,
        counters: &FlxCtr,
        count: usize,
        frequent_read: bool,
    ) -> Self {
        let old = self.entries(self.slots.expect("an adaptive table has fine locks"));
        let new = Self::allocate(
            counters,
            count,
            frequent_read && count <= LCK_AUTO_MAX_LOCKS_FREQ_READ_RW_LOCKS,
            |index| {
                if index < NLOCKS_WITH_ITEM_COUNTERS {
                    old[index].entry.nitems.load(Ordering::Relaxed)
                } else {
                    0
                }
            },
        );
        std::mem::replace(self, new)
    }

    /// Acquire `RLOCK_HASH`. Only a frequent-read bucket lock consults the reader group, inside
    /// `read_lock`.
    #[inline(always)]
    pub(in crate::db) fn read(&self, hash: usize) -> HashReadLock<'_> {
        let mask = self.count() - 1;
        let index = hash & mask;
        let guard = self
            .slots
            .map(|slots| self.entries(slots)[index].entry.pinned().read());
        HashReadLock {
            _guard: guard,
            mask,
            index,
        }
    }

    /// `RLOCK_HASH` of a table `db_print_hash` marks thread safe while crash dumping:
    /// `NULL`, no lock taken.
    // Port of erts/emulator/beam/erl_db_hash.c (RLOCK_HASH: `tb->common.is_thread_safe`;
    // db_print_hash), OTP-29.1.1.
    pub(in crate::db) fn read_thread_safe(&self, hash: usize) -> HashReadLock<'_> {
        let mask = self.count() - 1;
        HashReadLock {
            _guard: None,
            mask,
            index: hash & mask,
        }
    }

    /// Acquire `WLOCK_HASH_GET_LCK_AND_CTR`. A coarse table is already exclusively locked.
    // Port of erl_db_hash.c (WLOCK_HASH_GET_LCK_AND_CTR, wlock_after_failed_trylock), OTP-29.1.1.
    #[inline(always)]
    pub(in crate::db) fn write(
        &self,
        hash: usize,
        resize_state: Option<&AtomicUsize>,
        fixed: impl FnOnce() -> bool,
    ) -> HashWriteLock<'_> {
        let count = self.count();
        let mask = count - 1;
        let index = hash & mask;
        let guard = self.slots.map(|slots| {
            let entry = &self.entries(slots)[index].entry;
            if let Some(state) = resize_state {
                if let Some(guard) = entry.pinned().try_write() {
                    let stat =
                        entry.lck_stat.load(Ordering::Relaxed) + LCK_AUTO_UNCONTENDED_STAT_CONTRIB;
                    entry.lck_stat.store(stat, Ordering::Relaxed);
                    if stat < LCK_AUTO_SHRINK_LIMIT && !fixed() {
                        if count > NLOCKS_WITH_ITEM_COUNTERS
                            && state.load(Ordering::Relaxed) == RESIZE_NORMAL
                        {
                            state.store(RESIZE_SHRINK, Ordering::Relaxed);
                        } else {
                            entry.lck_stat.store(0, Ordering::Relaxed);
                        }
                    }
                    guard
                } else {
                    wlock_after_failed_trylock(entry, count, state, fixed)
                }
            } else {
                entry.pinned().write()
            }
        });
        HashWriteLock {
            _guard: guard,
            mask,
            index,
        }
    }
}

impl Drop for HashLocks {
    fn drop(&mut self) {
        // The counters were updated by `free`; an array still here belongs to a table that is
        // freed at emulator exit.
        if let Some(slots) = self.slots {
            Self::free_array(slots, self.count);
        }
    }
}

/// A held bucket read lock; a coarse table needs no separate bucket lock. Dropping it is
/// `RUNLOCK_HASH` (erl_db_hash.c:501).
pub(in crate::db) struct HashReadLock<'a> {
    _guard: Option<EthrRwMutexReadGuard<'a>>,
    mask: usize,
    index: usize,
}

impl HashReadLock<'_> {
    /// `RUNLOCK_HASH` before next_slot acquires a different stripe.
    #[inline]
    pub(in crate::db) fn runlock(&mut self) {
        drop(self._guard.take());
    }

    fn covers(&self, slot: usize) -> bool {
        slot & self.mask == self.index
    }
}

/// A held bucket write lock. Dropping it is `WUNLOCK_HASH` (erl_db_hash.c:508).
pub(in crate::db) struct HashWriteLock<'a> {
    _guard: Option<EthrRwMutexWriteGuard<'a>>,
    mask: usize,
    index: usize,
}

impl HashWriteLock<'_> {
    fn covers(&self, slot: usize) -> bool {
        slot & self.mask == self.index
    }
}

/// erts `handle->bp` with `handle->u.hash.lck_ctr`: the bucket link of the record that
/// `db_lookup_dbterm_hash` holds until `db_finalize_dbterm_hash`. On a fine-locked table the
/// handle owns the WLOCK_HASH stripe; under the table write lock it keeps the exclusive borrow
/// of the table storage it walked.
// Port of erts/emulator/beam/erl_db_util.h (DbUpdateHandle.bp, DbUpdateHandle.u.hash),
// OTP-29.1.1.
pub(in crate::db) struct HashBp<'a> {
    /// Taken by `release`.
    owner: Option<HashBpReleased<'a>>,
    /// `lck_ctr`: the stripe lock of a fine-locked table.
    lck: Option<EthrRwMutexWriteGuard<'a>>,
    link: NonNull<Option<HashDbTerm>>,
}

/// The table storage of a [`HashBp`], given back by `WUNLOCK_HASH`.
pub(in crate::db) enum HashBpReleased<'a> {
    Locked(&'a HashStorage),
    Exclusive(&'a mut HashStorage),
}

impl<'a> HashBp<'a> {
    /// Walk the bucket at `slot` under the held stripe `lock`; `find` returns the record link.
    #[inline(always)]
    pub(in crate::db) fn locked<R, E>(
        storage: &'a HashStorage,
        segtab: &'a Segtab,
        slot: usize,
        mut lock: HashWriteLock<'a>,
        find: impl for<'x> FnOnce(
            &'x mut HashBucket,
        ) -> Result<Option<(&'x mut Option<HashDbTerm>, R)>, E>,
    ) -> Result<Option<(Self, R)>, E> {
        let found = find(segtab.bucket_mut(slot, &mut lock))?
            .map(|(link, found)| (NonNull::from(link), found));
        Ok(found.map(|(link, found)| {
            (
                Self {
                    link,
                    owner: Some(HashBpReleased::Locked(storage)),
                    lck: lock._guard,
                },
                found,
            )
        }))
    }

    /// Walk the table storage held under the exclusive table lock; `find` returns the record
    /// link.
    #[inline(always)]
    pub(in crate::db) fn exclusive<R, E>(
        storage: &'a mut HashStorage,
        find: impl for<'x> FnOnce(
            &'x mut HashStorage,
        ) -> Result<Option<(&'x mut Option<HashDbTerm>, R)>, E>,
    ) -> Result<Option<(Self, R)>, E> {
        let found = find(storage)?.map(|(link, found)| (NonNull::from(link), found));
        Ok(found.map(|(link, found)| {
            (
                Self {
                    link,
                    owner: Some(HashBpReleased::Exclusive(storage)),
                    lck: None,
                },
                found,
            )
        }))
    }

    /// `*handle->bp`.
    #[inline(always)]
    pub(in crate::db) fn link(&mut self) -> &mut Option<HashDbTerm> {
        self.parts().0
    }

    /// `*handle->bp` and the table storage around it.
    #[inline(always)]
    pub(in crate::db) fn parts(&mut self) -> (&mut Option<HashDbTerm>, &HashStorage) {
        let storage = match &self.owner {
            Some(HashBpReleased::Locked(storage)) => *storage,
            Some(HashBpReleased::Exclusive(storage)) => &**storage,
            None => unreachable!("the record link is used before WUNLOCK_HASH"),
        };
        // SAFETY: the link is in a bucket of a segment allocated apart from `HashStorage`, so it
        // does not overlap the storage view. The bucket stays exclusively ours while the stripe
        // lock or the exclusive storage borrow is held, and `&mut self` is the only path to it.
        (unsafe { self.link.as_mut() }, storage)
    }

    /// `WUNLOCK_HASH` of an update that leaves the table as it is.
    #[inline(always)]
    pub(in crate::db) fn unlock(&mut self) {
        drop(self.lck.take());
    }

    /// `WUNLOCK_HASH`: end the link and give back the table storage.
    #[inline(always)]
    pub(in crate::db) fn release(&mut self) -> HashBpReleased<'a> {
        drop(self.lck.take());
        self.owner.take().expect("the record lock is released once")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use similar_asserts::assert_eq;

    #[test]
    fn write_statistics_request_growth_and_shrink_when_unfixed() {
        // The slot locks are ethread rwmutexes, whose type `ethr_rwmutex_init_opt` settles from
        // the late-init topology that erl_start set up on the booted runtime.
        crate::nif_test_support::start_nif_test_scheduler();
        let counters = FlxCtr::new(false);
        let mut locks = HashLocks::new(&counters, 64, false);
        let state = AtomicUsize::new(RESIZE_NORMAL);
        let entry = &locks.entries(locks.slots.unwrap())[0].entry;
        entry.lck_stat.store(LCK_AUTO_GROW_LIMIT, Ordering::Relaxed);
        drop(wlock_after_failed_trylock(
            entry,
            locks.count(),
            &state,
            || true,
        ));
        assert_eq!(state.load(Ordering::Relaxed), RESIZE_NORMAL);

        drop(wlock_after_failed_trylock(
            entry,
            locks.count(),
            &state,
            || false,
        ));
        assert_eq!(state.load(Ordering::Relaxed), RESIZE_GROW);

        locks.replace(&counters, 128, false).free(&counters);
        state.store(RESIZE_NORMAL, Ordering::Relaxed);
        let entry = &locks.entries(locks.slots.unwrap())[0].entry;
        entry
            .lck_stat
            .store(LCK_AUTO_SHRINK_LIMIT, Ordering::Relaxed);
        drop(locks.write(0, Some(&state), || false));
        assert_eq!(state.load(Ordering::Relaxed), RESIZE_SHRINK);
    }
}
