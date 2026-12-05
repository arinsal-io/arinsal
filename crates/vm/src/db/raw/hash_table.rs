//! Port of erts/emulator/beam/erl_db_hash.c and erl_db_hash.h, OTP-29.1.1.

use crate::db::hash::{HashBucket, HashNode};
use crate::db::rwmtx::RwMtx;
use arinsal_alloc::typed::{AllocBlock, ErtsAlcType, erts_alloc_enomem};
use arinsal_drv::misc_aux_work::erts_schedule_thr_prgr_later_cleanup_op_from_thread;
use arinsal_term::Term;
use arinsal_thr_progress::ErtsThrPrgrLaterOp;
use std::cell::UnsafeCell;
use std::mem::size_of;
use std::ptr::{self, NonNull};
use std::sync::atomic::{AtomicIsize, AtomicPtr, AtomicUsize, Ordering};

pub(in crate::db) const FIRST_SEGSZ: usize = 256;
pub(in crate::db) const EXT_SEGSZ: usize = 2048;
const NSEG_1: usize = 1;
const NSEG_2: usize = 256;
const NSEG_INC: usize = 128;

type Segment = UnsafeCell<HashBucket>;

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
    prev_segtab: *mut *mut Segment,
    prev_nsegs: usize,
    nsegs: usize,
    segtab: [*mut Segment; 0],
}

/// `ErtsContainerStruct(segtab, struct ext_segtab, segtab)`.
fn ext_segtab_of(segtab: *mut *mut Segment) -> *mut ExtSegtab {
    segtab
        .wrapping_byte_sub(std::mem::offset_of!(ExtSegtab, segtab))
        .cast()
}

fn ext_segtab_words(nsegs: usize) -> usize {
    erts_ets_hash_sizeof_ext_segtab() + nsegs
}

/// Words in the extended hash segment directory header before its pointer array.
// Port of erts/emulator/beam/erl_db_hash.c (erts_ets_hash_sizeof_ext_segtab), OTP-29.1.1.
pub(crate) const fn erts_ets_hash_sizeof_ext_segtab() -> usize {
    std::mem::offset_of!(ExtSegtab, segtab).div_ceil(size_of::<usize>())
}

fn segment_index(slot: usize) -> usize {
    (slot + EXT_SEGSZ - FIRST_SEGSZ) / EXT_SEGSZ
}

fn allocate(words: usize) -> AllocBlock {
    AllocBlock::new(ErtsAlcType::DB_SEG, words)
        .unwrap_or_else(|_| erts_alloc_enomem(ErtsAlcType::DB_SEG, words * size_of::<u64>()))
}

fn allocate_segment(slots: usize) -> *mut Segment {
    const { assert!(size_of::<Segment>() == size_of::<u64>()) };
    let allocation = allocate(slots).into_raw().cast::<Segment>().as_ptr();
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

fn free_segment(segment: *mut Segment, slots: usize) {
    // SAFETY: this unlinked segment owns exactly `slots` initialized buckets and is unreachable
    // to readers. The original allocation used one heap word per bucket.
    unsafe {
        ptr::slice_from_raw_parts_mut(segment, slots).drop_in_place();
        drop(AllocBlock::from_raw(
            NonNull::new_unchecked(segment.cast()),
            ErtsAlcType::DB_SEG,
            slots,
        ));
    }
}

// Port of erl_db_hash.c (dealloc_ext_segtab), OTP-29.1.1.
fn dealloc_ext_segtab(data: *mut ()) {
    let directory = data.cast::<ExtSegtab>();
    // SAFETY: the only owners to call this callback unlink the extended table and exclude readers
    // by holding the table write lock or waiting for a thread-progress interval.
    unsafe {
        drop(AllocBlock::from_raw(
            NonNull::new_unchecked(data.cast()),
            ErtsAlcType::DB_SEG,
            ext_segtab_words((*directory).nsegs),
        ));
    }
}

/// `DbTableHash.segtab`, `first_segtab` and `nsegs`: `segtab` points at `first_segtab` or at the
/// array of the current `ext_segtab`.
// Port of erts/emulator/beam/erl_db_hash.h (DbTableHash), OTP-29.1.1.
#[repr(C)]
pub(in crate::db) struct Segtab {
    segtab: AtomicPtr<*mut Segment>,
    first_segtab: [*mut Segment; NSEG_1],
    /// Protected by `is_resizing` or the table write lock.
    nsegs: AtomicUsize,
}

// SAFETY: the table owns all its segments and moving their pointers leaves the buckets live.
unsafe impl Send for Segtab {}
// SAFETY: readers and writers access bucket heads under their hash lock or exclusively under
// the table lock. Only the resizing thread publishes or removes directory entries.
unsafe impl Sync for Segtab {}

impl Segtab {
    /// The directory initially contains the one mandatory segment. `segtab` is set by
    /// `init_in_place` once the table is at its final address.
    pub(in crate::db) fn new() -> Self {
        Self {
            segtab: AtomicPtr::new(ptr::null_mut()),
            first_segtab: [allocate_segment(FIRST_SEGSZ)],
            nsegs: AtomicUsize::new(NSEG_1),
        }
    }

    /// `SET_SEGTAB(tb, tb->first_segtab)` in the allocated table; the table never moves again.
    // Port of erts/emulator/beam/erl_db_hash.c (db_create_hash), OTP-29.1.1.
    pub(in crate::db) fn init_in_place(&mut self) {
        let first = self.first_segtab.as_mut_ptr();
        *self.segtab.get_mut() = first;
    }

    /// The words of every extended segment table kept on the `prev_segtab` chain.
    pub(in crate::db) fn ext_segtab_words(&self) -> usize {
        let mut segtab = self.segtab.load(Ordering::Acquire);
        let mut nsegs = self.nsegs.load(Ordering::Relaxed);
        let mut words = 0;
        while nsegs > NSEG_1 {
            let est = ext_segtab_of(segtab);
            // SAFETY: the published directory and its predecessors remain live until thread
            // progress, or for the duration of the caller's exclusive table borrow.
            let (count, previous, previous_count) =
                unsafe { ((*est).nsegs, (*est).prev_segtab, (*est).prev_nsegs) };
            words += ext_segtab_words(count);
            segtab = previous;
            nsegs = previous_count;
        }
        words
    }

    // Port of erl_db_hash.c (SEGTAB, SLOT_IX_TO_SEG_IX, BUCKET), OTP-29.1.1.
    #[inline(always)]
    fn bucket_ptr(&self, slot: usize) -> *mut HashBucket {
        let segtab = self.segtab.load(Ordering::Acquire);
        // SAFETY: callers access an allocated slot under its lock. An old extended directory
        // remains allocated until every managed thread using that directory reaches progress.
        unsafe {
            (*segtab.add(segment_index(slot)))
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
    pub(in crate::db) fn alloc_seg(&mut self, nslots: usize) {
        // SAFETY: the exclusive reference excludes every competing resize and bucket access.
        unsafe { self.alloc_seg_raw(nslots) };
    }

    /// Add the segment at `nslots` while the sole resizer holds `is_resizing`.
    pub(in crate::db) fn alloc_seg_resizing(
        &self,
        nslots: usize,
        _resize: &crate::db::hash::ResizeGuard<'_>,
    ) {
        // SAFETY: only the resizer can publish a directory and the new slot indexes cannot be
        // observed by bucket readers until the owner publishes nactive.
        unsafe { self.alloc_seg_raw(nslots) };
    }

    // Port of erl_db_hash.c (alloc_ext_segtab, alloc_seg), OTP-29.1.1.
    unsafe fn alloc_seg_raw(&self, nslots: usize) {
        let index = segment_index(nslots);
        let mut segtab = self.segtab.load(Ordering::Relaxed);
        let nsegs = self.nsegs.load(Ordering::Relaxed);
        if index == nsegs {
            let count = if nsegs == NSEG_1 {
                NSEG_2
            } else {
                nsegs + NSEG_INC
            };
            let est = allocate(ext_segtab_words(count))
                .into_raw()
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
                let entries = ptr::addr_of_mut!((*est).segtab).cast::<*mut Segment>();
                ptr::copy_nonoverlapping(segtab, entries, nsegs);
                entries.add(nsegs).write_bytes(0, count - nsegs);
                segtab = entries;
            }
            self.segtab.store(segtab, Ordering::Release);
            self.nsegs.store(count, Ordering::Relaxed);
        }
        // SAFETY: index is now within the live directory. The new bucket range is invisible to
        // readers until nactive includes it.
        unsafe { segtab.add(index).write(allocate_segment(EXT_SEGSZ)) };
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
        counters: &crate::db::flxctr::FlxCtr,
    ) -> (usize, isize) {
        let (segment, slots) = if nslots == FIRST_SEGSZ {
            let segment = std::mem::replace(&mut self.first_segtab[0], ptr::null_mut());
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
            let mut row = buckets[index].get_mut().head.take();
            while let Some(mut object) = row {
                row = object.prefix.next.take();
                counters.add(
                    crate::db::MEM_COUNTER_ID,
                    -(object.db_size_words() as isize),
                );
                records += 1;
            }
        }
        segment.dealloc_slots(false, slots);
        (slots, records)
    }

    /// Unlink the top segment after its last active bucket has been removed under its hash lock.
    pub(in crate::db) fn remove_seg_resizing(
        &self,
        nslots: usize,
        _resize: &crate::db::hash::ResizeGuard<'_>,
    ) -> RemovedSegment {
        // SAFETY: the resizer owns directory publication and the removed buckets are inactive.
        unsafe { self.remove_seg_raw(nslots) }
    }

    // Port of erl_db_hash.c (remove_seg), OTP-29.1.1.
    unsafe fn remove_seg_raw(&self, nslots: usize) -> RemovedSegment {
        let index = segment_index(nslots) - 1;
        let segtab = self.segtab.load(Ordering::Relaxed);
        // SAFETY: this is the allocated top segment in the current directory.
        let segment = unsafe { segtab.add(index).read() };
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
        if !self.first_segtab[0].is_null() {
            free_segment(self.first_segtab[0], FIRST_SEGSZ);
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
    pub(in crate::db) fn dealloc(self, concurrent: bool) {
        self.dealloc_slots(concurrent, EXT_SEGSZ);
    }

    fn dealloc_slots(self, concurrent: bool, slots: usize) {
        if !self.retired.is_null() {
            if concurrent {
                // SAFETY: the header has been unlinked and will only be used by old readers
                // until the later op frees it. The embedded later-op node is not queued elsewhere.
                let (op, bytes) = unsafe {
                    (
                        &raw mut (*self.retired).later_op,
                        ext_segtab_words((*self.retired).nsegs) * size_of::<u64>(),
                    )
                };
                erts_schedule_thr_prgr_later_cleanup_op_from_thread(
                    dealloc_ext_segtab,
                    self.retired.cast(),
                    op,
                    bytes,
                );
            } else {
                dealloc_ext_segtab(self.retired.cast());
            }
        }
        free_segment(self.segment, slots);
    }
}

pub(in crate::db) const NLOCKS_WITH_ITEM_COUNTERS: usize = 64;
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
    lock: RwMtx,
}

// Port of erl_db_hash.c (wlock_after_failed_trylock), OTP-29.1.1.
fn wlock_after_failed_trylock(
    entry: &HashLockAndCounter,
    count: usize,
    state: &AtomicUsize,
    fixed: impl FnOnce() -> bool,
) {
    entry.lock.write_lock();
    let stat = entry.lck_stat.load(Ordering::Relaxed) + LCK_AUTO_CONTENDED_STAT_CONTRIB;
    entry.lck_stat.store(stat, Ordering::Relaxed);
    if stat > LCK_AUTO_GROW_LIMIT && !fixed() {
        if count < LCK_AUTO_MAX_LOCKS && state.load(Ordering::Relaxed) == RESIZE_NORMAL {
            state.store(RESIZE_GROW, Ordering::Relaxed);
        } else {
            entry.lck_stat.store(0, Ordering::Relaxed);
        }
    }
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
    fn allocate(count: usize, frequent_read: bool, nitems: impl Fn(usize) -> isize) -> Self {
        let slots = allocate(count * LOCK_SLOT_SIZE / size_of::<u64>())
            .into_raw()
            .cast::<FineLockSlot>();
        for index in 0..count {
            // SAFETY: this allocation has count uninitialized slots with machine-word alignment.
            unsafe {
                slots.as_ptr().add(index).write(FineLockSlot {
                    entry: HashLockAndCounter {
                        lock: if frequent_read {
                            RwMtx::new_freq_read()
                        } else {
                            RwMtx::new()
                        },
                        nitems: AtomicIsize::new(nitems(index)),
                        lck_stat: AtomicIsize::new(0),
                    },
                    padding: [0; LOCK_SLOT_SIZE - size_of::<HashLockAndCounter>()],
                });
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
    pub(in crate::db) fn new(count: usize, frequent_read: bool) -> Self {
        if count == 1 {
            Self { count, slots: None }
        } else {
            Self::allocate(count, frequent_read, |_| 0)
        }
    }

    /// Traversal step and number of buckets sharing a lock modulo the slot index.
    #[inline(always)]
    pub(in crate::db) fn count(&self) -> usize {
        self.count
    }

    /// The current array may have switched from frequent-read to normal rwmutexes.
    pub(in crate::db) fn is_frequent_read(&self) -> bool {
        self.slots
            .is_some_and(|slots| self.entries(slots)[0].entry.lock.is_frequent_read())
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
    pub(in crate::db) fn replace(&mut self, count: usize, frequent_read: bool) -> Self {
        let old = self.entries(self.slots.expect("an adaptive table has fine locks"));
        let new = Self::allocate(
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

    /// Acquire `RLOCK_HASH`. Only a frequent-read bucket lock consults the reader group.
    #[inline(always)]
    pub(in crate::db) fn read(&self, hash: usize) -> HashReadLock<'_> {
        self.read_lock(hash, |lock| lock.calling_reader_group())
    }

    /// Acquire `RLOCK_HASH` with the scheduler's known reader group.
    #[inline(always)]
    pub(in crate::db) fn read_at(&self, hash: usize, group: usize) -> HashReadLock<'_> {
        self.read_lock(hash, |_| group)
    }

    #[inline(always)]
    fn read_lock(&self, hash: usize, group: impl FnOnce(&RwMtx) -> usize) -> HashReadLock<'_> {
        let mask = self.count() - 1;
        let index = hash & mask;
        let lock = self.slots.map(|slots| {
            let lock = &self.entries(slots)[index].entry.lock;
            let group = group(lock);
            lock.read_lock(group);
            (lock, group)
        });
        HashReadLock { lock, mask, index }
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
        let lock = self.slots.map(|slots| {
            let entry = &self.entries(slots)[index].entry;
            if let Some(state) = resize_state {
                if entry.lock.try_write_lock() {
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
                } else {
                    wlock_after_failed_trylock(entry, count, state, fixed);
                }
            } else {
                entry.lock.write_lock();
            }
            &entry.lock
        });
        HashWriteLock { lock, mask, index }
    }
}

impl Drop for HashLocks {
    fn drop(&mut self) {
        if let Some(slots) = self.slots {
            // SAFETY: the array owns its count initialized slots. Exclusive access during
            // replacement ensures nobody retains an old lock.
            unsafe {
                ptr::slice_from_raw_parts_mut(slots.as_ptr(), self.count).drop_in_place();
                drop(AllocBlock::from_raw(
                    slots.cast(),
                    ErtsAlcType::DB_SEG,
                    self.count * LOCK_SLOT_SIZE / size_of::<u64>(),
                ));
            }
        }
    }
}

/// A held bucket read lock; a coarse table needs no separate bucket lock.
pub(in crate::db) struct HashReadLock<'a> {
    lock: Option<(&'a RwMtx, usize)>,
    mask: usize,
    index: usize,
}

impl HashReadLock<'_> {
    fn covers(&self, slot: usize) -> bool {
        slot & self.mask == self.index
    }
}

impl Drop for HashReadLock<'_> {
    // Port of erts/emulator/beam/erl_db_hash.c:501 (RUNLOCK_HASH), OTP-29.1.1.
    #[inline(always)]
    fn drop(&mut self) {
        if let Some((lock, group)) = self.lock {
            lock.read_unlock(group);
        }
    }
}

/// A held bucket write lock.
pub(in crate::db) struct HashWriteLock<'a> {
    lock: Option<&'a RwMtx>,
    mask: usize,
    index: usize,
}

impl HashWriteLock<'_> {
    fn covers(&self, slot: usize) -> bool {
        slot & self.mask == self.index
    }
}

impl Drop for HashWriteLock<'_> {
    // Port of erts/emulator/beam/erl_db_hash.c:508 (WUNLOCK_HASH), OTP-29.1.1.
    #[inline(always)]
    fn drop(&mut self) {
        if let Some(lock) = self.lock {
            lock.write_unlock();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use similar_asserts::assert_eq;

    #[test]
    fn write_statistics_request_growth_and_shrink_when_unfixed() {
        arinsal_difftest::start_test_allocators();
        let mut locks = HashLocks::new(64, false);
        let state = AtomicUsize::new(RESIZE_NORMAL);
        let entry = &locks.entries(locks.slots.unwrap())[0].entry;
        entry.lck_stat.store(LCK_AUTO_GROW_LIMIT, Ordering::Relaxed);
        wlock_after_failed_trylock(entry, locks.count(), &state, || true);
        entry.lock.write_unlock();
        assert_eq!(state.load(Ordering::Relaxed), RESIZE_NORMAL);

        wlock_after_failed_trylock(entry, locks.count(), &state, || false);
        entry.lock.write_unlock();
        assert_eq!(state.load(Ordering::Relaxed), RESIZE_GROW);

        drop(locks.replace(128, false));
        state.store(RESIZE_NORMAL, Ordering::Relaxed);
        let entry = &locks.entries(locks.slots.unwrap())[0].entry;
        entry
            .lck_stat
            .store(LCK_AUTO_SHRINK_LIMIT, Ordering::Relaxed);
        drop(locks.write(0, Some(&state), || false));
        assert_eq!(state.load(Ordering::Relaxed), RESIZE_SHRINK);
    }
}
