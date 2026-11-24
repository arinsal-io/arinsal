//! ETS hash storage with OTP's segmented linear-hash directory.
//! Port of erts/emulator/beam/erl_db_hash.c, OTP-29.1.1.

use crate::flxctr::FlxCtr;
use crate::raw::{FixedDeletionState, FixedDeletions};
use crate::rwmtx::{RwMtxLock, RwMtxReadGuard, RwMtxWriteGuard};
use crate::{
    EtsError, HashDbTerm, HashScanEnd, MEM_COUNTER_ID, NITEMS_COUNTER_ID, StoredTerm, TableType,
    WriteConcurrency,
};
use arinsal_term::{HeapAlloc, Term, global_atoms, internal_hash};
use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicUsize, Ordering};

const FIRST_SEGMENT: usize = 256;
const EXT_SEGMENT: usize = 2048;
const NLOCKS_WITH_ITEM_COUNTERS: usize = 64;
// `sizeof(FixedDeletion)` in erl_db_hash.h is two machine words on supported 64-bit targets.
const FIXDEL_SIZE_WORDS: isize = 2;

// Slot state in erl_db_hash.c (match_traverse, match_traverse_continue), OTP-29.1.1.
struct MatchTraverse<'a> {
    slot: usize,
    bound_slots: Option<std::slice::Iter<'a, usize>>,
    iterations: isize,
}

impl MatchTraverse<'_> {
    // Port of erts/emulator/beam/erl_db_hash.c (next_slot, next_slot_w), OTP-29.1.1.
    #[inline(always)]
    fn stripe(
        &mut self,
        nactive: &AtomicUsize,
        nlocks: usize,
        mut visit: impl FnMut(usize) -> Result<(isize, bool), EtsError>,
    ) -> Result<Option<HashScanEnd>, EtsError> {
        if self.slot >= nactive.load(Ordering::Acquire) {
            return Err(EtsError::BadArg);
        }
        loop {
            let (visited, full) = visit(self.slot)?;
            self.iterations -= visited;
            if let Some(slots) = &mut self.bound_slots {
                if let Some(&slot) = slots.next() {
                    self.slot = slot;
                    return Ok(None);
                }
                return Ok(Some(self.end(None, None)));
            }
            let mut next = self.slot + nlocks;
            let same_stripe = next < nactive.load(Ordering::Acquire);
            if !same_stripe {
                next = (next + 1) & (nlocks - 1);
                if next == 0 {
                    return Ok(Some(self.end(None, None)));
                }
            }
            if full {
                return Ok(Some(self.end(None, Some(next))));
            }
            if self.iterations <= 0 {
                return Ok(Some(self.end(Some(next), None)));
            }
            self.slot = next;
            if !same_stripe {
                return Ok(None);
            }
        }
    }

    fn end(&self, trap_slot: Option<usize>, chunk_slot: Option<usize>) -> HashScanEnd {
        HashScanEnd {
            iterations_left: self.iterations,
            trap_slot,
            chunk_slot,
        }
    }
}

// Port of erts/emulator/beam/erl_db_hash.c (match_traverse, match_traverse_continue), OTP-29.1.1.
#[inline(always)]
fn match_traverse(
    from: usize,
    key_slots: Option<&[usize]>,
    iterations: isize,
    mut stripe: impl FnMut(&mut MatchTraverse<'_>) -> Result<Option<HashScanEnd>, EtsError>,
) -> Result<HashScanEnd, EtsError> {
    let mut traversal = MatchTraverse {
        slot: from,
        bound_slots: key_slots.map(<[usize]>::iter),
        iterations,
    };
    if let Some(slots) = &mut traversal.bound_slots {
        let Some(&first) = slots.next() else {
            return Ok(traversal.end(None, None));
        };
        traversal.slot = first;
    }
    loop {
        if let Some(end) = stripe(&mut traversal)? {
            return Ok(end);
        }
    }
}

/// Port of erts/emulator/beam/erl_term_hashing.c (make_internal_hash), OTP-29.1.1.
/// The scalar path avoids constructing the term-walk stack for immediate integers.
#[inline]
pub(super) fn ets_hash(term: Term) -> u64 {
    if let Some(atom) = term.as_atom() {
        // Port of erl_db_hash.c (MAKE_HASH atom fast path), OTP-29.1.1.
        return global_atoms().hvalue(atom).unwrap();
    }
    if term.as_small().is_some() {
        // Port of crates/term/src/internal_hash.rs:74-75 fast path, OTP-29.1.1.
        return mix64(term.tagged_word());
    }
    internal_hash(term)
}

#[inline]
fn mix64(mut hash: u64) -> u64 {
    hash ^= hash >> 33;
    hash = hash.wrapping_mul(0xff51_afd7_ed55_8ccd);
    hash ^= hash >> 33;
    hash = hash.wrapping_mul(0xc4ce_b9fe_1a85_ec53);
    hash ^ (hash >> 33)
}

/// Port of `HashNode` in erl_db_hash.h:41-49, OTP-29.1.1: the bucket link, the hash value and
/// the `HashDbTerm` are one block.
pub(super) type HashNode = crate::dbterm::Node<crate::dbterm::HashPrefix>;

/// What an update closure did with the object it was given.
pub(super) enum StoreOutcome {
    /// Nothing changed.
    Nothing,
    /// The found block was rewritten in place.
    InPlace,
    /// A new block replaces the found one, or is inserted when none was found.
    New(HashDbTerm),
}

/// Storage policy for one synchronous source-term insertion into a hash table.
#[derive(Clone, Copy)]
pub(super) struct SourceInsertOptions {
    pub(super) table_type: TableType,
    pub(super) keypos: usize,
    pub(super) compressed: bool,
    pub(super) prefix_words: usize,
    pub(super) fixed: bool,
    pub(super) new_only: bool,
}

/// Port of the bucket head in `struct segment` in erl_db_hash.c.
#[derive(Default)]
pub(super) struct HashBucket {
    head: Option<HashDbTerm>,
}

/// Result of one object callback in `match_traverse`'s write walk.
pub(super) enum HashModifyAction {
    Keep,
    Delete,
    Replace(HashDbTerm),
}

const _: () = assert!(std::mem::size_of::<HashBucket>() == 8);

#[derive(Clone, Copy)]
pub(super) struct HashIter<'a> {
    next: Option<&'a HashNode>,
}

#[derive(Clone, Copy)]
pub(super) struct RawHashIter<'a> {
    next: Option<&'a HashNode>,
}

impl<'a> Iterator for RawHashIter<'a> {
    type Item = &'a HashNode;

    fn next(&mut self) -> Option<Self::Item> {
        let node = self.next?;
        self.next = node.prefix.next.as_deref();
        Some(node)
    }
}

impl<'a> Iterator for HashIter<'a> {
    type Item = &'a HashNode;
    fn next(&mut self) -> Option<Self::Item> {
        loop {
            let node = self.next?;
            self.next = node.prefix.next.as_deref();
            if !node.prefix.pseudo_deleted() {
                return Some(node);
            }
        }
    }
}

fn alloc_bucket_slice(len: usize) -> Box<[HashBucket]> {
    std::iter::repeat_with(HashBucket::default)
        .take(len)
        .collect::<Vec<_>>()
        .into_boxed_slice()
}

/// Segmented bucket directory for one lock stripe, porting `DbTableHash.first_segtab[1]` and
/// `segtab` (`erl_db_hash.h:78-79`, `erl_db_hash.c:163-191, 3409-3448`), OTP-29.1.1:
/// the initial segment is allocated at exact `FIRST_SEGSZ` size without an `ext_segtab`, and
/// extended segments grow and shrink in exact `EXT_SEGSZ` (`2048`-bucket) units without doubling
/// capacity or copying existing buckets.
pub(super) struct SegmentedBuckets {
    first: Box<[HashBucket]>,
    ext: Vec<Box<[HashBucket]>>,
    chunk_shift: u32,
    chunk_mask: usize,
}

impl SegmentedBuckets {
    fn new(first_len: usize, nlocks: usize) -> Self {
        let chunk_len = (EXT_SEGMENT / nlocks).max(1);
        debug_assert!(chunk_len.is_power_of_two());
        Self {
            first: alloc_bucket_slice(first_len),
            ext: Vec::new(),
            chunk_shift: chunk_len.trailing_zeros(),
            chunk_mask: chunk_len - 1,
        }
    }

    // Port of erts/emulator/beam/erl_db_hash.c:3409 (alloc_seg), OTP-29.1.1.
    fn extend_range(&mut self, start: usize, end: usize, stripe: usize, nlocks: usize) {
        let added = stripe_bucket_count_in(start, end, stripe, nlocks);
        if added > 0 {
            let chunk_len = 1usize << self.chunk_shift;
            debug_assert_eq!(added, chunk_len);
            self.ext.push(alloc_bucket_slice(chunk_len));
        }
    }

    // Port of erts/emulator/beam/erl_db_hash.c:3466 (free_seg), OTP-29.1.1.
    fn shrink_to(&mut self, total_buckets: usize) {
        let ext_buckets = total_buckets.saturating_sub(self.first.len());
        debug_assert_eq!(ext_buckets & self.chunk_mask, 0);
        self.ext.truncate(ext_buckets >> self.chunk_shift);
    }

    fn reset(&mut self) {
        self.ext.clear();
        self.ext.shrink_to_fit();
        for bucket in &mut self.first {
            bucket.head = None;
        }
    }
}

impl std::ops::Index<usize> for SegmentedBuckets {
    type Output = HashBucket;

    #[inline]
    fn index(&self, index: usize) -> &Self::Output {
        let first_len = self.first.len();
        if index < first_len {
            &self.first[index]
        } else {
            let rem = index - first_len;
            &self.ext[rem >> self.chunk_shift][rem & self.chunk_mask]
        }
    }
}

impl std::ops::IndexMut<usize> for SegmentedBuckets {
    #[inline]
    fn index_mut(&mut self, index: usize) -> &mut Self::Output {
        let first_len = self.first.len();
        if index < first_len {
            &mut self.first[index]
        } else {
            let rem = index - first_len;
            &mut self.ext[rem >> self.chunk_shift][rem & self.chunk_mask]
        }
    }
}

struct Stripe {
    buckets: StripeBuckets,
    /// `DbTableHashLockAndCounter.u.lck_ctr.nitems`, kept by the first `NLOCKS_WITH_ITEM_COUNTERS`
    /// locks of a table with decentralized counters.
    nitems: AtomicIsize,
}

enum StripeBuckets {
    Plain(SegmentedBuckets),
    /// erts `db_hash_slot` lock: a frequent-read rwmutex when the table has `DB_FREQ_READ`,
    /// otherwise a normal one.
    Locked(RwMtxLock<SegmentedBuckets>),
}

enum StripeReadGuard<'a> {
    Plain(&'a SegmentedBuckets),
    Locked(RwMtxReadGuard<'a, SegmentedBuckets>),
}

impl std::ops::Deref for StripeReadGuard<'_> {
    type Target = SegmentedBuckets;

    #[inline]
    fn deref(&self) -> &Self::Target {
        match self {
            Self::Plain(buckets) => buckets,
            Self::Locked(guard) => guard,
        }
    }
}

type StripeWriteGuard<'a> = RwMtxWriteGuard<'a, SegmentedBuckets>;

// WLOCK_HASH borrows a stripe under LCK_WRITE_REC, or uses the table write lock already held.
pub(super) enum HashTableWrite<'a> {
    FineLocked(&'a HashStorage),
    Exclusive(&'a mut HashStorage),
}

enum WriteStripes<'a> {
    FineLocked(&'a [Stripe]),
    Exclusive(&'a mut [Stripe]),
}

impl WriteStripes<'_> {
    fn with<R>(&mut self, index: usize, f: impl FnOnce(&mut SegmentedBuckets) -> R) -> R {
        match self {
            Self::FineLocked(stripes) => f(&mut stripes[index].buckets.write()),
            Self::Exclusive(stripes) => f(stripes[index].buckets.get_mut()),
        }
    }
}

impl HashTableWrite<'_> {
    fn with_stripes<R>(
        &mut self,
        f: impl FnOnce(WriteStripes<'_>, &AtomicUsize, usize, u32, &FixedDeletions, &FlxCtr) -> R,
    ) -> R {
        match self {
            Self::FineLocked(table) => f(
                WriteStripes::FineLocked(&table.stripes),
                &table.nactive,
                table.nlocks,
                table.lock_shift,
                &table.fixdel,
                &table.counters,
            ),
            Self::Exclusive(table) => f(
                WriteStripes::Exclusive(&mut table.stripes),
                &table.nactive,
                table.nlocks,
                table.lock_shift,
                &table.fixdel,
                &table.counters,
            ),
        }
    }

    fn table(&self) -> &HashStorage {
        match self {
            Self::FineLocked(table) => table,
            Self::Exclusive(table) => table,
        }
    }

    /// Remove pseudo-deleted objects while keeping the appropriate write lock for each bucket.
    // Port of erts/emulator/beam/erl_db_hash.c (db_unfix_table_hash), OTP-29.1.1.
    pub(super) fn unfix(&mut self, mut is_fixed: impl FnMut() -> bool) {
        self.with_stripes(|mut stripes, nactive, nlocks, shift, fixdel, counters| {
            'restart: loop {
                let mut detached = fixdel.detach();
                while let Some(mut entry) = detached.head() {
                    loop {
                        let purge = stripes.with(entry.slot & (nlocks - 1), |buckets| {
                            if is_fixed() {
                                return None;
                            }
                            let mut free_us = None;
                            let mut memory_delta = 0;
                            if entry.slot < nactive.load(Ordering::Acquire) {
                                let mut link = &mut buckets[entry.slot >> shift].head;
                                while let Some(node) = link.as_mut() {
                                    if node.prefix.pseudo_deleted() {
                                        let mut node = link.take().expect("current hash link");
                                        *link = node.prefix.next.take();
                                        memory_delta -= node.db_size_words() as isize;
                                        node.prefix.next = free_us;
                                        free_us = Some(node);
                                    } else {
                                        link = &mut link
                                            .as_mut()
                                            .expect("current hash link")
                                            .prefix
                                            .next;
                                    }
                                }
                            }
                            Some((free_us, memory_delta))
                        });
                        let Some((free_us, memory_delta)) = purge else {
                            detached.set_head_state(entry);
                            fixdel.restore(detached);
                            if !is_fixed() {
                                continue 'restart;
                            }
                            return;
                        };
                        free_term_list(free_us);
                        if memory_delta != 0 {
                            counters.add(MEM_COUNTER_ID, memory_delta);
                        }
                        if !entry.all || entry.slot == 0 {
                            break;
                        }
                        entry.slot -= 1;
                    }
                    detached.pop_head();
                    counters.add(MEM_COUNTER_ID, -FIXDEL_SIZE_WORDS);
                }
                return;
            }
        });
    }
}

impl StripeBuckets {
    // Port of erl_db_hash.c (RLOCK_HASH is NULL for non-fine tables) and
    // :1035-1041 (DB_FREQ_READ selects frequent-read stripe locks), OTP-29.1.1.
    fn new(bucket_count: usize, nlocks: usize, fine_grained: bool, frequent_read: bool) -> Self {
        let buckets = SegmentedBuckets::new(bucket_count, nlocks);
        if !fine_grained {
            Self::Plain(buckets)
        } else if frequent_read {
            Self::Locked(RwMtxLock::new_freq_read(buckets))
        } else {
            Self::Locked(RwMtxLock::new(buckets))
        }
    }

    #[inline]
    fn read(&self) -> StripeReadGuard<'_> {
        self.read_at(arinsal_term::current_reader_group())
    }

    /// Read lock in reader group `group`, the scheduler id of the caller.
    #[inline]
    fn read_at(&self, group: usize) -> StripeReadGuard<'_> {
        match self {
            Self::Plain(buckets) => StripeReadGuard::Plain(buckets),
            Self::Locked(lock) => StripeReadGuard::Locked(lock.read_at(group)),
        }
    }

    #[inline]
    fn write(&self) -> StripeWriteGuard<'_> {
        match self {
            Self::Plain(_) => panic!("non-fine hash stripe cannot be write-locked"),
            Self::Locked(lock) => lock.write(),
        }
    }

    fn get_mut(&mut self) -> &mut SegmentedBuckets {
        match self {
            Self::Plain(buckets) => buckets,
            Self::Locked(lock) => lock.get_mut(),
        }
    }
}

impl Stripe {
    fn new(bucket_count: usize, nlocks: usize, fine_grained: bool, frequent_read: bool) -> Self {
        Self {
            buckets: StripeBuckets::new(bucket_count, nlocks, fine_grained, frequent_read),
            nitems: AtomicIsize::new(0),
        }
    }
}

fn stripe_bucket_count_before(end: usize, stripe: usize, nlocks: usize) -> usize {
    if end <= stripe {
        0
    } else {
        1 + (end - 1 - stripe) / nlocks
    }
}

fn stripe_bucket_count_in(start: usize, end: usize, stripe: usize, nlocks: usize) -> usize {
    stripe_bucket_count_before(end, stripe, nlocks)
        - stripe_bucket_count_before(start, stripe, nlocks)
}

fn split_bucket_chain(
    mut current: Option<HashDbTerm>,
    new_slot: usize,
    mask: usize,
) -> (Option<HashDbTerm>, Option<HashDbTerm>) {
    let (mut keep, mut moved) = (None, None);
    let (mut keep_tail, mut moved_tail) = (&mut keep, &mut moved);
    while let Some(mut node) = current {
        current = node.prefix.next.take();
        if node.prefix.pseudo_deleted() {
            continue;
        }
        if node.prefix.hvalue() as usize & mask == new_slot {
            *moved_tail = Some(node);
            moved_tail = &mut moved_tail.as_mut().unwrap().prefix.next;
        } else {
            *keep_tail = Some(node);
            keep_tail = &mut keep_tail.as_mut().unwrap().prefix.next;
        }
    }
    (keep, moved)
}

fn split_bucket(
    source: &mut HashBucket,
    destination: &mut HashBucket,
    new_slot: usize,
    mask: usize,
) {
    let (keep, moved) = split_bucket_chain(source.head.take(), new_slot, mask);
    source.head = keep;
    destination.head = moved;
}

// Port of erts/emulator/beam/erl_db_hash.c (shrink, db_unfix_table_hash), OTP-29.1.1.
fn purge_pseudo_deleted(mut current: Option<HashDbTerm>) -> (Option<HashDbTerm>, isize) {
    let mut live = None;
    let mut tail = &mut live;
    let mut memory_delta = 0;
    while let Some(mut node) = current {
        current = node.prefix.next.take();
        if !node.prefix.pseudo_deleted() {
            *tail = Some(node);
            tail = &mut tail.as_mut().unwrap().prefix.next;
        } else {
            memory_delta -= node.db_size_words() as isize;
        }
    }
    (live, memory_delta)
}

// Port of erts/emulator/beam/erl_db_hash.c (add_fixed_deletion, alloc_fixdel, link_fixdel), OTP-29.1.1.
fn add_fixed_deletion(
    fixdel: &FixedDeletions,
    counters: &FlxCtr,
    slot: usize,
    fixed_count: impl Fn() -> usize,
    fixated_by_me: usize,
) -> bool {
    counters.add(MEM_COUNTER_ID, FIXDEL_SIZE_WORDS);
    if !fixdel.link(
        FixedDeletionState {
            slot,
            all: false,
            trap: false,
        },
        fixed_count,
        fixated_by_me,
    ) {
        counters.add(MEM_COUNTER_ID, -FIXDEL_SIZE_WORDS);
        return false;
    }
    true
}

/// Port of erts/emulator/beam/erl_db_hash.c, OTP-29.1.1.
pub(super) struct HashStorage {
    stripes: Box<[Stripe]>,
    nlocks: usize,
    /// `log2(nlocks)`: the lock count is a power of two, so stripe and bucket indexes are a mask
    /// and a shift, as erts' `GET_LOCK_MASK`/`DB_HASH_LOCK_MASK` do.
    lock_shift: u32,
    /// `tb->common.counters`: the item count and the object memory of the table.
    counters: FlxCtr,
    pub(super) nactive: AtomicUsize,
    szm: AtomicUsize,
    pub(super) nslots: AtomicUsize,
    initial_slots: usize,
    auto_lock_count: AtomicUsize,
    /// erts `tb->is_resizing`: at most one thread grows or shrinks the table at a time, and a
    /// thread that finds it set does not wait.
    is_resizing: AtomicBool,
    /// erts `tb->fixdel`: the buckets that hold pseudo-deleted nodes, so the last unfix purges
    /// those buckets instead of walking the whole table.
    fixdel: FixedDeletions,
}

/// Holds `is_resizing` until dropped (erts `done_resizing`).
struct ResizeGuard<'a>(&'a AtomicBool);

impl Drop for ResizeGuard<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

impl HashStorage {
    /// Try to become the one resizing thread.
    // Port of erts/emulator/beam/erl_db_hash.c (begin_resizing), OTP-29.1.1.
    fn begin_resizing(&self) -> Option<ResizeGuard<'_>> {
        (!self.is_resizing.load(Ordering::Acquire)
            && !self.is_resizing.swap(true, Ordering::Acquire))
        .then(|| ResizeGuard(&self.is_resizing))
    }

    /// Port of erts/emulator/beam/erl_db_hash.c, OTP-29.1.1.
    pub(super) fn new(
        write_concurrency: WriteConcurrency,
        decentralized_counters: bool,
        read_concurrency: bool,
    ) -> Self {
        let locks = match write_concurrency {
            WriteConcurrency::Disabled if decentralized_counters => NLOCKS_WITH_ITEM_COUNTERS,
            WriteConcurrency::Disabled => 1,
            WriteConcurrency::Enabled | WriteConcurrency::Auto => 64,
            WriteConcurrency::Fixed(count) => {
                let count = count.max(if decentralized_counters {
                    NLOCKS_WITH_ITEM_COUNTERS
                } else {
                    64
                });
                1 << (usize::BITS - count.leading_zeros() - 1)
            }
        };
        let mut initial_slots = FIRST_SEGMENT;
        while locks > initial_slots {
            initial_slots += EXT_SEGMENT;
        }
        Self {
            stripes: (0..locks)
                .map(|stripe| {
                    Stripe::new(
                        stripe_bucket_count_in(0, initial_slots, stripe, locks),
                        locks,
                        write_concurrency != WriteConcurrency::Disabled,
                        read_concurrency,
                    )
                })
                .collect(),
            nlocks: locks,
            lock_shift: locks.trailing_zeros(),
            counters: FlxCtr::new(decentralized_counters, 2),
            nactive: AtomicUsize::new(FIRST_SEGMENT),
            szm: AtomicUsize::new(FIRST_SEGMENT - 1),
            nslots: AtomicUsize::new(initial_slots),
            initial_slots,
            auto_lock_count: AtomicUsize::new(locks),
            is_resizing: AtomicBool::new(false),
            fixdel: FixedDeletions::new(),
        }
    }

    /// Port of erts/emulator/beam/erl_db_hash.c (hash_to_ix), OTP-29.1.1.
    #[inline]
    pub(super) fn slot_index(&self, hval: u64) -> usize {
        let szm = self.szm.load(Ordering::Acquire);
        let index = hval as usize & szm;
        if index >= self.nactive.load(Ordering::Relaxed) {
            index & (szm >> 1)
        } else {
            index
        }
    }

    /// Port of erts/emulator/beam/erl_db_hash.c, OTP-29.1.1.
    #[inline]
    fn make_hash(term: Term) -> u64 {
        ets_hash(term) >> 1
    }

    /// Port of erts/emulator/beam/erl_db_hash.c, OTP-29.1.1.
    pub(super) fn lock_count(&self) -> usize {
        self.auto_lock_count.load(Ordering::Relaxed)
    }

    #[inline]
    pub(super) fn size(&self) -> usize {
        self.counters.read_approx(NITEMS_COUNTER_ID).max(0) as usize
    }

    /// `DbTable.common.counters`.
    pub(super) fn counters(&self) -> &FlxCtr {
        &self.counters
    }

    /// `IS_DECENTRALIZED_CTRS`.
    #[inline]
    fn is_decentralized_ctrs(&self) -> bool {
        self.counters.is_decentralized()
    }

    /// Return the table-owned object words from the memory counter.
    pub(super) fn object_memory_words(&self) -> isize {
        self.counters.read_approx(MEM_COUNTER_ID)
    }

    pub(super) fn reset_object_memory(&self) {
        self.counters.reset(MEM_COUNTER_ID);
    }

    /// `RESET_NITEMS`.
    pub(super) fn reset_nitems(&self) {
        self.counters.reset(NITEMS_COUNTER_ID);
    }

    /// `ERTS_DB_ALC_MEM_UPDATE_` of the table.
    #[inline]
    fn add_object_memory(&self, delta: isize) {
        if delta != 0 {
            self.counters.add(MEM_COUNTER_ID, delta);
        }
    }

    /// `ADD_NITEMS`.
    // Port of erts/emulator/beam/erl_db_hash.c (ADD_NITEMS), OTP-29.1.1.
    #[inline]
    pub(super) fn add_items(&self, hval: u64, delta: isize) {
        if self.is_decentralized_ctrs() {
            let counter = &self.stripes[hval as usize % NLOCKS_WITH_ITEM_COUNTERS].nitems;
            counter.fetch_add(delta, Ordering::Relaxed);
        }
        self.counters.add(NITEMS_COUNTER_ID, delta);
    }

    /// `NITEMS_ESTIMATE`.
    // Port of erts/emulator/beam/erl_db_hash.c (NITEMS_ESTIMATE), OTP-29.1.1.
    #[inline]
    fn estimated_items(&self, hval: u64) -> isize {
        if self.is_decentralized_ctrs() {
            self.stripes[hval as usize % NLOCKS_WITH_ITEM_COUNTERS]
                .nitems
                .load(Ordering::Relaxed)
                * NLOCKS_WITH_ITEM_COUNTERS as isize
        } else {
            self.counters.read_centralized(NITEMS_COUNTER_ID)
        }
    }

    #[inline]
    pub(super) fn nactive(&self) -> usize {
        self.nactive.load(Ordering::Acquire)
    }

    /// Port of erts/emulator/beam/erl_db_hash.c, OTP-29.1.1.
    #[inline]
    fn stripe_index(&self, slot: usize) -> usize {
        slot & (self.nlocks - 1)
    }

    #[inline]
    fn segment_bucket_mut(&mut self, slot: usize) -> &mut HashBucket {
        &mut self.stripes[self.stripe_index(slot)].buckets.get_mut()[slot >> self.lock_shift]
    }

    /// Hold the bucket's hash stripe while its borrowed terms are consumed.
    // Port of erts/emulator/beam/erl_db_hash.c (RLOCK_HASH), OTP-29.1.1.
    fn with_bucket<R>(&self, slot: usize, visit: impl FnOnce(&HashBucket) -> R) -> Option<R> {
        let stripe = &self.stripes[self.stripe_index(slot)];
        let buckets = stripe.buckets.read();
        (slot < self.nactive()).then(|| visit(&buckets[slot >> self.lock_shift]))
    }

    /// Keep the key's write stripe held through the complete bucket mutation.
    // Port of erts/emulator/beam/erl_db_hash.c (WLOCK_HASH), OTP-29.1.1.
    fn with_hash_bucket_mut<R>(
        &self,
        hvalue: u64,
        visit: impl FnOnce(usize, &mut HashBucket) -> R,
    ) -> R {
        let mut visit = Some(visit);
        loop {
            let slot = self.slot_index(hvalue);
            let stripe = &self.stripes[self.stripe_index(slot)];
            let mut buckets = stripe.buckets.write();
            if self.slot_index(hvalue) == slot {
                return visit.take().unwrap()(slot, &mut buckets[slot >> self.lock_shift]);
            }
        }
    }

    /// Insert a prepared object under its hash stripe.
    pub(super) fn insert_shared(
        &self,
        mut object: HashDbTerm,
        hash: u64,
        table_type: TableType,
        keypos: usize,
        fixed: bool,
        new_only: bool,
    ) -> bool {
        let hvalue = hash >> 1;
        object.prefix.set_hvalue(hvalue);
        let (accepted, added, memory_delta, _) = self
            .with_hash_bucket_mut(hvalue, |_slot, bucket| {
                put_in_bucket(bucket, object, table_type, keypos, new_only)
            });
        self.add_object_memory(memory_delta);
        if added {
            self.add_items(hash, 1);
            self.grow_after_insert(hash, fixed);
        }
        accepted
    }

    /// Insert a live source term while holding its bucket write lock, so that a set overwrite
    /// reuses the existing HashDbTerm block.
    // Port of erts/emulator/beam/erl_db_hash.c (db_put_hash), OTP-29.1.1.
    pub(super) fn insert_term_shared(
        &self,
        term: Term,
        key: Term,
        hash: u64,
        options: SourceInsertOptions,
    ) -> Result<bool, EtsError> {
        let hvalue = hash >> 1;
        let (accepted, added, memory_delta, _) = self
            .with_hash_bucket_mut(hvalue, |_slot, bucket| {
                put_term_in_bucket(bucket, term, key, hvalue, options)
            })?;
        self.add_object_memory(memory_delta);
        if added {
            self.add_items(hash, 1);
            self.grow_after_insert(hash, options.fixed);
        }
        Ok(accepted)
    }

    /// Exclusive-table variant of [`Self::insert_term_shared`].
    // Port of erts/emulator/beam/erl_db_hash.c (db_put_hash), OTP-29.1.1.
    pub(super) fn insert_term_exclusive(
        &mut self,
        term: Term,
        key: Term,
        hash: u64,
        options: SourceInsertOptions,
    ) -> Result<bool, EtsError> {
        let hvalue = hash >> 1;
        let slot = self.slot_index(hvalue);
        let stripe = self.stripe_index(slot);
        let bucket = &mut self.stripes[stripe].buckets.get_mut()[slot >> self.lock_shift];
        let (accepted, added, memory_delta, _) =
            put_term_in_bucket(bucket, term, key, hvalue, options)?;
        self.add_object_memory(memory_delta);
        if added {
            self.add_items(hash, 1);
            self.maybe_grow(options.fixed, options.keypos);
        }
        Ok(accepted)
    }

    /// Insert a prepared object into the bucket owned by the caller's exclusive table lock.
    // Port of erts/emulator/beam/erl_db_hash.c (db_put_hash), OTP-29.1.1.
    pub(super) fn insert_exclusive(
        &mut self,
        mut object: HashDbTerm,
        hash: u64,
        table_type: TableType,
        keypos: usize,
        fixed: bool,
        new_only: bool,
    ) -> bool {
        let hvalue = hash >> 1;
        object.prefix.set_hvalue(hvalue);
        let slot = self.slot_index(hvalue);
        let (accepted, added, memory_delta, _) = put_in_bucket(
            self.segment_bucket_mut(slot),
            object,
            table_type,
            keypos,
            new_only,
        );
        self.add_object_memory(memory_delta);
        if added {
            self.add_items(hash, 1);
            self.maybe_grow(fixed, keypos);
        }
        accepted
    }

    /// `insert_exclusive` with the extra hash-bag comparison reductions reported by erts.
    pub(super) fn insert_exclusive_counted(
        &mut self,
        mut object: HashDbTerm,
        hash: u64,
        table_type: TableType,
        keypos: usize,
        fixed: bool,
        new_only: bool,
    ) -> (bool, usize) {
        let hvalue = hash >> 1;
        object.prefix.set_hvalue(hvalue);
        let slot = self.slot_index(hvalue);
        let (accepted, added, memory_delta, extra_reds) = put_in_bucket(
            self.segment_bucket_mut(slot),
            object,
            table_type,
            keypos,
            new_only,
        );
        self.add_object_memory(memory_delta);
        if added {
            self.add_items(hash, 1);
            self.maybe_grow(fixed, keypos);
        }
        (accepted, extra_reds)
    }

    /// Delete all objects at a key while holding its write stripe.
    pub(super) fn delete_key_shared(&self, key: Term, hash: u64, keypos: usize, fixed: bool) {
        let (count, memory_delta, free_us) =
            self.with_hash_bucket_mut(hash >> 1, |slot, bucket| {
                erase_in_bucket(bucket, hash >> 1, keypos, key, || {
                    fixed
                        && add_fixed_deletion(
                            &self.fixdel,
                            &self.counters,
                            slot,
                            || usize::from(fixed),
                            0,
                        )
                })
            });
        self.add_object_memory(memory_delta);
        if count != 0 {
            self.add_items(hash, -count);
            self.shrink_after_delete_shared(self.estimated_items(hash), fixed);
        }
        free_term_list(free_us);
    }

    /// `delete_key_shared` for a table without fine-grained locks, which the caller owns.
    // Port of erts/emulator/beam/erl_db_hash.c (db_erase_hash), OTP-29.1.1.
    pub(super) fn delete_key_exclusive(
        &mut self,
        key: Term,
        hash: u64,
        keypos: usize,
        fixed: bool,
    ) {
        let slot = self.slot_index(hash >> 1);
        let fixdel = &self.fixdel;
        let counters = &self.counters;
        let nlocks = self.nlocks;
        let lock_shift = self.lock_shift;
        let bucket = &mut self.stripes[slot & (nlocks - 1)].buckets.get_mut()[slot >> lock_shift];
        let (count, memory_delta, free_us) =
            erase_in_bucket(bucket, hash >> 1, keypos, key, || {
                fixed && add_fixed_deletion(fixdel, counters, slot, || usize::from(fixed), 0)
            });
        self.add_object_memory(memory_delta);
        if count != 0 {
            self.add_items(hash, -count);
            // Port of erts/emulator/beam/erl_db_hash.c (try_shrink/shrink), OTP-29.1.1.
            let nitems = self.estimated_items(hash);
            if !fixed && nitems < self.shrink_limit() as isize {
                for _ in 0..5 {
                    if nitems >= self.shrink_limit() as isize || self.nactive() <= FIRST_SEGMENT {
                        break;
                    }
                    self.shrink(false);
                }
            }
        }
        free_term_list(free_us);
    }

    // Port of erts/emulator/beam/erl_db.c (do_update_counter), OTP-29.1.1.
    pub(super) fn update_counter_shared(
        &self,
        key: Term,
        hash: u64,
        keypos: usize,
        operations: &[crate::CounterOp],
    ) -> Option<smallvec::SmallVec<[Term; 4]>> {
        self.with_hash_bucket_mut(hash >> 1, |_slot, bucket| {
            let mut node = bucket.head.as_deref_mut();
            let object = loop {
                let current = node?;
                if !current.prefix.pseudo_deleted()
                    && current.prefix.hvalue() == hash >> 1
                    && exact_key(current.key(keypos), key)
                {
                    break current;
                }
                node = current.prefix.next.as_deref_mut();
            };
            if !object.compressed_elements().is_empty() {
                return None;
            }
            let mut updated: smallvec::SmallVec<[(usize, i64); 4]> = smallvec::SmallVec::new();
            let mut results = smallvec::SmallVec::new();
            for operation in operations {
                if operation.position == keypos || operation.position == 0 {
                    return None;
                }
                let index = operation.position - 1;
                let old = match updated.iter().rev().find(|(at, _)| *at == index) {
                    Some(&(_, value)) => value,
                    None => object.tuple_element(index)?.as_small()?,
                };
                let mut next = old.checked_add(operation.increment)?;
                if let Some((threshold, reset)) = operation.threshold
                    && if operation.increment < 0 {
                        next < threshold
                    } else {
                        next > threshold
                    }
                {
                    next = reset;
                }
                results.push(Term::small(next)?);
                updated.push((index, next));
            }
            for (index, value) in updated {
                if !object.set_immediate_element(index, Term::small(value)?) {
                    return None;
                }
            }
            Some(results)
        })
    }

    // Port of erts/emulator/beam/erl_db_hash.c (db_lookup_dbterm_hash) and
    // erl_db.c (do_update_counter), OTP-29.1.1.
    pub(super) fn update_counter_one_shared(
        &self,
        key: Term,
        hash: u64,
        keypos: usize,
        increment: i64,
    ) -> Option<Term> {
        self.with_hash_bucket_mut(hash >> 1, |_slot, bucket| {
            let mut node = bucket.head.as_deref_mut();
            let object = loop {
                let current = node?;
                if !current.prefix.pseudo_deleted()
                    && current.prefix.hvalue() == hash >> 1
                    && exact_key(current.key(keypos), key)
                {
                    break current;
                }
                node = current.prefix.next.as_deref_mut();
            };
            if !object.compressed_elements().is_empty() {
                return None;
            }
            let index = keypos;
            let old = object.tuple_element(index)?.as_small()?;
            let next = Term::small(old.checked_add(increment)?)?;
            object.set_immediate_element(index, next).then_some(next)
        })
    }

    // Port of erts/emulator/beam/erl_db.c (do_update_element) and :1494-1683
    // (do_update_counter), OTP-29.1.1.
    pub(super) fn update_or_insert_shared<E>(
        &self,
        key: Term,
        hash: u64,
        keypos: usize,
        fixed: bool,
        update: impl FnOnce(Option<&mut HashDbTerm>) -> Result<StoreOutcome, E>,
    ) -> Result<bool, E> {
        let hvalue = hash >> 1;
        let mut update = Some(update);
        let (changed, inserted, memory_delta) =
            self.with_hash_bucket_mut(hvalue, |_slot, bucket| {
                let mut link = &mut bucket.head;
                while link.as_ref().is_some_and(|node| {
                    node.prefix.hvalue() != hvalue || !exact_key(node.key(keypos), key)
                }) {
                    link = &mut link.as_mut().unwrap().prefix.next;
                }
                let found = link.as_mut().filter(|node| !node.prefix.pseudo_deleted());
                let old_words = found.as_ref().map(|node| node.db_size_words());
                let outcome = update.take().unwrap()(found)?;
                let mut replacement = match outcome {
                    StoreOutcome::Nothing => return Ok((false, false, 0)),
                    StoreOutcome::InPlace => {
                        // The found block was rewritten (`replace_dbterm`).
                        let node = link.as_ref().expect("an in-place update found a node");
                        let delta = node.db_size_words() as isize
                            - old_words.expect("an in-place update found a node") as isize;
                        return Ok((true, false, delta));
                    }
                    StoreOutcome::New(replacement) => replacement,
                };
                replacement.prefix.set_hvalue(hvalue);
                if let Some(node) = link.as_mut() {
                    let revived = node.prefix.pseudo_deleted();
                    let memory_delta = replacement.db_size_words() as isize
                        - if revived {
                            0
                        } else {
                            node.db_size_words() as isize
                        };
                    // Port of erl_db_hash.c (db_put_hash): the new block takes the old one's
                    // place in the chain.
                    replacement.prefix.next = node.prefix.next.take();
                    *link = Some(replacement);
                    if revived {
                        self.add_items(hash, 1);
                        return Ok((true, true, memory_delta));
                    }
                    return Ok((true, false, memory_delta));
                }
                let memory_delta = replacement.db_size_words() as isize;
                replacement.prefix.next = link.take();
                *link = Some(replacement);
                self.add_items(hash, 1);
                Ok((true, true, memory_delta))
            })?;
        self.add_object_memory(memory_delta);
        if inserted {
            self.grow_after_insert(hash, fixed);
        }
        Ok(changed)
    }

    /// `update_or_insert_shared` while the caller owns the table's exclusive lock.
    // Port of erts/emulator/beam/erl_db_hash.c (db_lookup_dbterm_hash/db_finalize_dbterm_hash),
    // OTP-29.1.1.
    pub(super) fn update_or_insert_exclusive<E>(
        &mut self,
        key: Term,
        hash: u64,
        keypos: usize,
        fixed: bool,
        update: impl FnOnce(Option<&mut HashDbTerm>) -> Result<StoreOutcome, E>,
    ) -> Result<bool, E> {
        let hvalue = hash >> 1;
        let slot = self.slot_index(hvalue);
        let stripe = self.stripe_index(slot);
        let mut link = &mut self.stripes[stripe].buckets.get_mut()[slot >> self.lock_shift].head;
        while link
            .as_ref()
            .is_some_and(|node| node.prefix.hvalue() != hvalue || !exact_key(node.key(keypos), key))
        {
            link = &mut link.as_mut().unwrap().prefix.next;
        }
        let found = link.as_mut().filter(|node| !node.prefix.pseudo_deleted());
        let old_words = found.as_ref().map(|node| node.db_size_words());
        let outcome = update(found)?;
        let mut replacement = match outcome {
            StoreOutcome::Nothing => return Ok(false),
            StoreOutcome::InPlace => {
                let node = link.as_ref().expect("an in-place update found a node");
                let delta = node.db_size_words() as isize
                    - old_words.expect("an in-place update found a node") as isize;
                self.add_object_memory(delta);
                return Ok(true);
            }
            StoreOutcome::New(replacement) => replacement,
        };
        replacement.prefix.set_hvalue(hvalue);
        let (inserted, memory_delta) = if let Some(node) = link.as_mut() {
            let revived = node.prefix.pseudo_deleted();
            let memory_delta = replacement.db_size_words() as isize
                - if revived {
                    0
                } else {
                    node.db_size_words() as isize
                };
            replacement.prefix.next = node.prefix.next.take();
            *link = Some(replacement);
            (revived, memory_delta)
        } else {
            let memory_delta = replacement.db_size_words() as isize;
            replacement.prefix.next = link.take();
            *link = Some(replacement);
            (true, memory_delta)
        };
        self.add_object_memory(memory_delta);
        if inserted {
            self.add_items(hash, 1);
            self.maybe_grow(fixed, keypos);
        }
        Ok(true)
    }

    pub(super) fn delete_object_shared(
        &self,
        key: Term,
        hash: u64,
        keypos: usize,
        object: Term,
        table_type: TableType,
        fixed: bool,
    ) {
        let (count, memory_delta) = self.with_hash_bucket_mut(hash >> 1, |slot, bucket| {
            erase_object_in_bucket(bucket, hash >> 1, keypos, key, object, table_type, || {
                fixed
                    && add_fixed_deletion(
                        &self.fixdel,
                        &self.counters,
                        slot,
                        || usize::from(fixed),
                        0,
                    )
            })
        });
        self.add_object_memory(memory_delta);
        if count != 0 {
            self.add_items(hash, -count);
            self.shrink_after_delete_shared(self.estimated_items(hash), fixed);
        }
    }

    /// `delete_object_shared` for a table without fine-grained locks, which the caller owns.
    pub(super) fn delete_object_exclusive(
        &mut self,
        key: Term,
        hash: u64,
        keypos: usize,
        object: Term,
        table_type: TableType,
        fixed: bool,
    ) {
        let slot = self.slot_index(hash >> 1);
        let fixdel = &self.fixdel;
        let counters = &self.counters;
        let nlocks = self.nlocks;
        let lock_shift = self.lock_shift;
        let bucket = &mut self.stripes[slot & (nlocks - 1)].buckets.get_mut()[slot >> lock_shift];
        let (count, memory_delta) =
            erase_object_in_bucket(bucket, hash >> 1, keypos, key, object, table_type, || {
                fixed && add_fixed_deletion(fixdel, counters, slot, || usize::from(fixed), 0)
            });
        self.add_object_memory(memory_delta);
        if count != 0 {
            self.add_items(hash, -count);
            self.shrink_after_delete(keypos, fixed);
        }
    }

    pub(super) fn take_shared<H: HeapAlloc>(
        &self,
        key: Term,
        hash: u64,
        keypos: usize,
        table_type: TableType,
        fixed: bool,
        dst: &mut H,
    ) -> Result<Vec<Term>, EtsError> {
        let (values, count, memory_delta) =
            self.with_hash_bucket_mut(hash >> 1, |slot, bucket| {
                take_in_bucket(bucket, hash >> 1, keypos, key, table_type, dst, || {
                    fixed
                        && add_fixed_deletion(
                            &self.fixdel,
                            &self.counters,
                            slot,
                            || usize::from(fixed),
                            0,
                        )
                })
            })?;
        self.add_object_memory(memory_delta);
        if count != 0 {
            self.add_items(hash, -count);
            self.shrink_after_delete_shared(self.estimated_items(hash), fixed);
        }
        Ok(values)
    }

    /// `take_shared` for a table without fine-grained locks, which the caller owns.
    pub(super) fn take_exclusive<H: HeapAlloc>(
        &mut self,
        key: Term,
        hash: u64,
        keypos: usize,
        table_type: TableType,
        fixed: bool,
        dst: &mut H,
    ) -> Result<Vec<Term>, EtsError> {
        let slot = self.slot_index(hash >> 1);
        let fixdel = &self.fixdel;
        let counters = &self.counters;
        let nlocks = self.nlocks;
        let lock_shift = self.lock_shift;
        let bucket = &mut self.stripes[slot & (nlocks - 1)].buckets.get_mut()[slot >> lock_shift];
        let (values, count, memory_delta) =
            take_in_bucket(bucket, hash >> 1, keypos, key, table_type, dst, || {
                fixed && add_fixed_deletion(fixdel, counters, slot, || usize::from(fixed), 0)
            })?;
        self.add_object_memory(memory_delta);
        if count != 0 {
            self.add_items(hash, -count);
            self.shrink_after_delete(keypos, fixed);
        }
        Ok(values)
    }

    fn shrink_after_delete_shared(&self, nitems: isize, fixed: bool) {
        // Port of erts/emulator/beam/erl_db_hash.c (try_shrink), OTP-29.1.1.
        if nitems >= self.shrink_limit() as isize {
            return;
        }
        let Some(_resize) = self.begin_resizing() else {
            return;
        };
        for _ in 0..5 {
            let nslots = self.nslots.load(Ordering::Relaxed);
            if nitems >= ((nslots.saturating_sub(EXT_SEGMENT)) / 2) as isize {
                break;
            }
            let old_active = self.nactive();
            if old_active <= FIRST_SEGMENT {
                break;
            }
            let source = old_active - 1;
            let low_mask = self.szm.load(Ordering::Relaxed) >> 1;
            let destination = source & low_mask;
            let stripe_index = self.stripe_index(source);
            debug_assert_eq!(stripe_index, self.stripe_index(destination));
            let mut buckets = self.stripes[stripe_index].buckets.write();
            if self.nactive() != old_active {
                drop(buckets);
                break;
            }
            if fixed {
                drop(buckets);
                break;
            }
            self.nactive.store(source, Ordering::Release);
            if destination == 0 {
                self.szm.store(low_mask, Ordering::Release);
            }
            let source_index = source >> self.lock_shift;
            let destination_index = destination >> self.lock_shift;
            let mut source_head = buckets[source_index].head.take();
            let mut memory_delta = 0;
            if let Some(mut head) = source_head.take() {
                let mut tail = &mut head;
                while tail.prefix.next.is_some() {
                    tail = tail.prefix.next.as_mut().unwrap();
                }
                tail.prefix.next = buckets[destination_index].head.take();
                (buckets[destination_index].head, memory_delta) = purge_pseudo_deleted(Some(head));
            }
            drop(buckets);
            self.add_object_memory(memory_delta);
            if nslots - source >= EXT_SEGMENT {
                let new_slots = self.nslots.fetch_sub(EXT_SEGMENT, Ordering::Relaxed) - EXT_SEGMENT;
                for (index, stripe) in self.stripes.iter().enumerate() {
                    stripe.buckets.write().shrink_to(stripe_bucket_count_before(
                        new_slots,
                        index,
                        self.nlocks,
                    ));
                }
            }
        }
    }

    // Port of erts/emulator/beam/erl_db_hash.c (grow), OTP-29.1.1.
    fn grow_after_insert(&self, hash: u64, fixed: bool) {
        if fixed {
            return;
        }
        // Port of erts/emulator/beam/erl_db_hash.c (db_finalize_dbterm_hash and the
        // `loop_limit` of grow), OTP-29.1.1.
        for _ in 0..5 {
            if self.estimated_items(hash) <= self.nactive() as isize || !self.grow_one(hash) {
                break;
            }
        }
    }

    /// One bucket split; false when another thread is resizing or nothing is left to do.
    // Port of erts/emulator/beam/erl_db_hash.c (grow), OTP-29.1.1.
    fn grow_one(&self, hash: u64) -> bool {
        let Some(resize) = self.begin_resizing() else {
            return false;
        };
        let nitems = self.estimated_items(hash);
        let old_active = self.nactive();
        if nitems <= old_active as isize {
            return false;
        }
        let old_slots = self.nslots.load(Ordering::Relaxed);
        if old_active == old_slots {
            let end = old_slots + EXT_SEGMENT;
            for (index, stripe) in self.stripes.iter().enumerate() {
                stripe
                    .buckets
                    .write()
                    .extend_range(old_slots, end, index, self.nlocks);
            }
            self.nslots.store(end, Ordering::Relaxed);
        }
        let old_mask = self.szm.load(Ordering::Relaxed);
        let (source, new_mask) = if old_active <= old_mask {
            (old_active & (old_mask >> 1), old_mask)
        } else {
            (0, (old_mask << 1) | 1)
        };
        let destination = old_active;
        let source_lock = self.stripe_index(source);
        let destination_lock = self.stripe_index(destination);
        let (mut source_buckets, destination_buckets) = if source_lock <= destination_lock {
            let source_buckets = self.stripes[source_lock].buckets.write();
            let destination_buckets = (source_lock != destination_lock)
                .then(|| self.stripes[destination_lock].buckets.write());
            (source_buckets, destination_buckets)
        } else {
            let destination_buckets = self.stripes[destination_lock].buckets.write();
            let source_buckets = self.stripes[source_lock].buckets.write();
            (source_buckets, Some(destination_buckets))
        };

        // The routing change and the split share the same write-lock scope.
        self.nactive.store(old_active + 1, Ordering::Relaxed);
        if source == 0 {
            self.szm.store(new_mask, Ordering::Release);
        }
        drop(resize);

        let source_index = source >> self.lock_shift;
        let destination_index = destination >> self.lock_shift;
        if let Some(mut destination_buckets) = destination_buckets {
            split_bucket(
                &mut source_buckets[source_index],
                &mut destination_buckets[destination_index],
                destination,
                new_mask,
            );
        } else {
            let (keep, moved) = split_bucket_chain(
                source_buckets[source_index].head.take(),
                destination,
                new_mask,
            );
            source_buckets[source_index].head = keep;
            source_buckets[destination_index].head = moved;
        }
        true
    }

    pub(super) fn with_objects_hash<R>(
        &self,
        hval: u64,
        visit: impl FnOnce(HashIter<'_>) -> R,
    ) -> R {
        self.with_objects_hash_at(hval, arinsal_term::current_reader_group(), visit)
    }

    /// `with_objects_hash` in reader group `group`.
    #[inline]
    pub(super) fn with_objects_hash_at<R>(
        &self,
        hval: u64,
        group: usize,
        visit: impl FnOnce(HashIter<'_>) -> R,
    ) -> R {
        let hvalue = hval >> 1;
        // Port of erts/emulator/beam/erl_db_hash.c (db_get_hash, RLOCK_HASH), OTP-29.1.1:
        // without fine-grained locking, the caller's table lock keeps the hash directory
        // stable, so lookup computes its slot once and reads the bucket without a stripe lock.
        if matches!(self.stripes[0].buckets, StripeBuckets::Plain(_)) {
            let slot = self.slot_index(hvalue);
            let stripe = &self.stripes[self.stripe_index(slot)];
            let StripeBuckets::Plain(buckets) = &stripe.buckets else {
                unreachable!("all hash stripes use the same lock mode");
            };
            return visit(HashIter {
                next: buckets[slot >> self.lock_shift].head.as_deref(),
            });
        }
        loop {
            let slot = self.slot_index(hvalue);
            let stripe = &self.stripes[self.stripe_index(slot)];
            let buckets = stripe.buckets.read_at(group);
            if self.slot_index(hvalue) == slot {
                return visit(HashIter {
                    next: buckets[slot >> self.lock_shift].head.as_deref(),
                });
            }
        }
    }

    pub(super) fn with_raw_objects_hash<R>(
        &self,
        hval: u64,
        visit: impl FnOnce(RawHashIter<'_>) -> R,
    ) -> R {
        let hvalue = hval >> 1;
        loop {
            let slot = self.slot_index(hvalue);
            let stripe = &self.stripes[self.stripe_index(slot)];
            let buckets = stripe.buckets.read();
            if self.slot_index(hvalue) == slot {
                return visit(RawHashIter {
                    next: buckets[slot >> self.lock_shift].head.as_deref(),
                });
            }
        }
    }

    pub(super) fn try_for_each_value<E>(
        &self,
        mut visit: impl FnMut(&StoredTerm) -> Result<(), E>,
    ) -> Result<(), E> {
        self.try_for_each_value_while(|object| {
            visit(object)?;
            Ok(true)
        })
    }

    /// Chain length and number of pseudo-deleted objects of every bucket.
    // Port of erts/emulator/beam/erl_db_hash.c (db_calc_stats_hash), OTP-29.1.1.
    pub(super) fn chain_lengths(&self) -> (Vec<usize>, usize) {
        let mut kept = 0;
        let lengths = (0..self.nactive())
            .map(|slot| {
                self.with_bucket(slot, |bucket| {
                    let mut length = 0;
                    for node in (RawHashIter {
                        next: bucket.head.as_deref(),
                    }) {
                        length += 1;
                        kept += usize::from(node.prefix.pseudo_deleted());
                    }
                    length
                })
                .unwrap_or(0)
            })
            .collect();
        (lengths, kept)
    }

    pub(super) fn try_for_each_value_while<E>(
        &self,
        mut visit: impl FnMut(&StoredTerm) -> Result<bool, E>,
    ) -> Result<(), E> {
        for slot in 0..self.nactive() {
            let Some(keep_going) = self.with_bucket(slot, |bucket| {
                for node in (HashIter {
                    next: bucket.head.as_deref(),
                }) {
                    if !visit(node)? {
                        return Ok::<_, E>(false);
                    }
                }
                Ok(true)
            }) else {
                continue;
            };
            let keep_going = keep_going?;
            if !keep_going {
                break;
            }
        }
        Ok(())
    }

    /// The live object at `key` in a set table, for an update in place.
    ///
    /// Port of erts/emulator/beam/erl_db_hash.c (db_lookup_dbterm_hash), OTP-29.1.1.
    pub(super) fn find_mut(&mut self, key: Term, keypos: usize) -> Option<&mut StoredTerm> {
        let hval = ets_hash(key);
        let slot = self.slot_index(hval >> 1);
        let mut next = self.segment_bucket_mut(slot).head.as_deref_mut();
        while let Some(node) = next {
            if !node.prefix.pseudo_deleted()
                && node.prefix.hvalue() == hval >> 1
                && arinsal_term::exact_eq(node.key(keypos), key)
            {
                return Some(node);
            }
            next = node.prefix.next.as_deref_mut();
        }
        None
    }

    /// Return the first live key in OTP's bucket order.
    ///
    /// Port of erts/emulator/beam/erl_db_hash.c, OTP-29.1.1.
    pub(super) fn raw_first(&self, keypos: usize) -> Option<Term> {
        for slot in 0..self.nactive() {
            if let Some(Some(key)) = self.with_bucket(slot, |bucket| {
                RawHashIter {
                    next: bucket.head.as_deref(),
                }
                .next()
                .map(|object| object.key(keypos))
            }) {
                return Some(key);
            }
        }
        None
    }

    /// Return a key's raw successor, preserving the hash directory walk order.
    ///
    /// Port of erts/emulator/beam/erl_db_hash.c, OTP-29.1.1.
    pub(super) fn raw_next(&self, key: Term, keypos: usize) -> Result<Option<Term>, EtsError> {
        let hash = ets_hash(key) >> 1;
        loop {
            let slot = self.slot_index(hash);
            let Some((found, in_slot)) = self.with_bucket(slot, |bucket| {
                let mut successor = None;
                let mut found = false;
                for node in (RawHashIter {
                    next: bucket.head.as_deref(),
                }) {
                    if !found {
                        if node.prefix.hvalue() == hash && exact_key(node.key(keypos), key) {
                            found = true;
                        }
                        continue;
                    }
                    if node.prefix.hvalue() != hash || !exact_key(node.key(keypos), key) {
                        successor = Some(node.key(keypos));
                        break;
                    }
                }
                (found, successor)
            }) else {
                continue;
            };
            if in_slot.is_some() {
                return Ok(in_slot);
            }
            if !found {
                return Err(EtsError::BadArg);
            }
            for slot in slot + 1..self.nactive() {
                if let Some(Some(key)) = self.with_bucket(slot, |bucket| {
                    RawHashIter {
                        next: bucket.head.as_deref(),
                    }
                    .next()
                    .map(|node| node.key(keypos))
                }) {
                    return Ok(Some(key));
                }
            }
            return Ok(None);
        }
    }

    /// Pseudo-delete the objects of the next buckets, until `loops` runs out.
    // Port of erts/emulator/beam/erl_db_hash.c (db_mark_all_deleted_hash), OTP-29.1.1.
    pub(super) fn mark_deleted_from(&mut self, loops: &mut isize) -> bool {
        let mut state = self.fixdel.head_mut();
        if !state.is_some_and(|state| state.all && state.trap) {
            self.counters.add(MEM_COUNTER_ID, FIXDEL_SIZE_WORDS);
            let linked = self.fixdel.link(
                FixedDeletionState {
                    slot: 0,
                    all: true,
                    trap: false,
                },
                || 1,
                0,
            );
            assert!(linked);
            state = self.fixdel.head_mut();
        }
        let mut state = state.expect("mark-all record was linked");
        let mut slot = if state.trap { state.slot } else { 0 };
        loop {
            let mut node = self.segment_bucket_mut(slot).head.as_deref_mut();
            while let Some(current) = node {
                current.prefix.set_pseudo_deleted(true);
                node = current.prefix.next.as_deref_mut();
            }
            slot += 1;
            *loops -= 1;
            if slot >= self.nactive() {
                state.slot = self.nactive() - 1;
                state.all = true;
                state.trap = false;
                self.fixdel.set_head_state(state);
                self.reset_nitems();
                return true;
            }
            if *loops <= 0 {
                state.slot = slot;
                state.all = true;
                state.trap = true;
                self.fixdel.set_head_state(state);
                return false;
            }
        }
    }

    /// Pseudo-delete every object at once, for callers that hold the table exclusively.
    // Port of erts/emulator/beam/erl_db_hash.c (db_mark_all_deleted_hash), OTP-29.1.1.
    pub(super) fn mark_all_deleted(&mut self) {
        self.counters.add(MEM_COUNTER_ID, FIXDEL_SIZE_WORDS);
        assert!(self.fixdel.link(
            FixedDeletionState {
                slot: self.nactive() - 1,
                all: true,
                trap: false,
            },
            || 1,
            0,
        ));
        for slot in 0..self.nactive() {
            let mut node = self.segment_bucket_mut(slot).head.as_deref_mut();
            while let Some(current) = node {
                current.prefix.set_pseudo_deleted(true);
                node = current.prefix.next.as_deref_mut();
            }
        }
    }

    /// Free every object and return to the initial single-segment layout.
    // Port of erts/emulator/beam/erl_db_hash.c (db_delete_all_objects_hash:
    // db_free_table_continue_hash + db_create_hash), OTP-29.1.1.
    pub(super) fn clear_buckets(&mut self) {
        let fixdel_count = self.fixdel.clear();
        self.add_object_memory(-(fixdel_count as isize) * FIXDEL_SIZE_WORDS);
        for stripe in self.stripes.iter_mut() {
            stripe.buckets.get_mut().reset();
            stripe.nitems.store(0, Ordering::Relaxed);
        }
        self.nactive.store(FIRST_SEGMENT, Ordering::Release);
        self.szm.store(FIRST_SEGMENT - 1, Ordering::Release);
        self.nslots.store(self.initial_slots, Ordering::Release);
    }

    /// Remove pseudo-deleted nodes once the last table fixation ends.
    // Port of erts/emulator/beam/erl_db_hash.c (db_unfix_table_hash), OTP-29.1.1.
    pub(super) fn unfix(&mut self, is_fixed: impl FnMut() -> bool) {
        HashTableWrite::Exclusive(self).unfix(is_fixed);
    }

    /// Detach all buckets (and, for a table being deleted, the pseudo-deleted list) so they can
    /// be released a few segments at a time, leaving the initial single-segment layout.
    // Port of erts/emulator/beam/erl_db_hash.c (db_free_table_continue_hash), OTP-29.1.1.
    pub(super) fn take_garbage(&mut self) -> HashGarbage {
        let nslots = self.nslots.load(Ordering::Relaxed);
        let mut segments = Vec::new();
        let mut start = 0;
        let mut end = FIRST_SEGMENT;
        while start < nslots {
            let mut segment = Vec::with_capacity(end - start);
            for slot in start..end.min(nslots) {
                let stripe = &mut self.stripes[slot & (self.nlocks - 1)];
                segment.push(std::mem::take(
                    &mut stripe.buckets.get_mut()[slot >> self.lock_shift],
                ));
            }
            segments.push(segment);
            start = end;
            end += EXT_SEGMENT;
        }
        self.clear_buckets();
        HashGarbage { segments }
    }

    pub(super) fn key_count(&self, keypos: usize) -> usize {
        let mut count = 0;
        for slot in 0..self.nactive() {
            let _ = self.with_bucket(slot, |bucket| {
                let mut keys = Vec::new();
                for object in (HashIter {
                    next: bucket.head.as_deref(),
                }) {
                    let key = object.key(keypos);
                    if !keys.iter().any(|&old| arinsal_term::exact_eq(old, key)) {
                        keys.push(key);
                        count += 1;
                    }
                }
            });
        }
        count
    }
}

impl HashTableWrite<'_> {
    /// Run the write callbacks of `match_traverse`, ending only at a bucket boundary.
    // Port of erts/emulator/beam/erl_db_hash.c (match_traverse, next_slot_w,
    // select_delete_on_match_res, select_replace_on_match_res), OTP-29.1.1.
    pub(super) fn match_traverse_write(
        &mut self,
        from: usize,
        key_slots: Option<&[usize]>,
        iterations: isize,
        fixed_count: impl Fn() -> usize,
        fixated_by_me: usize,
        mut action: impl FnMut(&StoredTerm) -> Result<HashModifyAction, EtsError>,
    ) -> Result<(HashScanEnd, usize), EtsError> {
        let mut changed = 0;
        let mut removed = 0;
        let mut memory_delta = 0;
        let mut free_us = None;
        let mut per_lock = [0isize; NLOCKS_WITH_ITEM_COUNTERS];
        let mut last_pseudo_delete = usize::MAX;
        let end = self.with_stripes(
            |mut stripes, nactive, nlocks, lock_shift, fixdel, counters| {
                match_traverse(from, key_slots, iterations, |traversal| {
                    stripes.with(traversal.slot & (nlocks - 1), |buckets| {
                        traversal.stripe(nactive, nlocks, |slot| {
                            let bucket = &mut buckets[slot >> lock_shift];
                            let mut visited = 0;
                            let mut link = &mut bucket.head;
                            while let Some(node) = link.as_ref() {
                                if node.prefix.pseudo_deleted() {
                                    link = &mut link.as_mut().unwrap().prefix.next;
                                    continue;
                                }
                                let callback = action(node)?;
                                match callback {
                                    HashModifyAction::Keep => {
                                        link = &mut link.as_mut().unwrap().prefix.next;
                                    }
                                    HashModifyAction::Delete => {
                                        let mut node =
                                            link.take().expect("match callback kept current link");
                                        let hash_value = node.prefix.hvalue();
                                        let pseudo_delete = fixed_count() > fixated_by_me
                                            && (slot == last_pseudo_delete
                                                || add_fixed_deletion(
                                                    fixdel,
                                                    counters,
                                                    slot,
                                                    &fixed_count,
                                                    fixated_by_me,
                                                ));
                                        if pseudo_delete {
                                            last_pseudo_delete = slot;
                                            node.prefix.set_pseudo_deleted(true);
                                            *link = Some(node);
                                            link = &mut link.as_mut().unwrap().prefix.next;
                                        } else {
                                            memory_delta -= node.db_size_words() as isize;
                                            *link = node.prefix.next.take();
                                            node.prefix.next = free_us.take();
                                            free_us = Some(node);
                                        }
                                        per_lock
                                            [hash_value as usize % NLOCKS_WITH_ITEM_COUNTERS] -= 1;
                                        removed += 1;
                                        changed += 1;
                                    }
                                    HashModifyAction::Replace(mut replacement) => {
                                        let mut node =
                                            link.take().expect("match callback kept current link");
                                        let old_words = node.db_size_words() as isize;
                                        let hash_value = node.prefix.hvalue();
                                        replacement.prefix.set_hvalue(hash_value);
                                        replacement.prefix.next = node.prefix.next.take();
                                        memory_delta +=
                                            replacement.db_size_words() as isize - old_words;
                                        *link = Some(replacement);
                                        link = &mut link.as_mut().unwrap().prefix.next;
                                        changed += 1;
                                    }
                                }
                                visited += 1;
                            }
                            Ok((visited, false))
                        })
                    })
                })
            },
        );
        free_term_list(free_us);
        let table = self.table();
        if removed != 0 {
            table.counters.add(NITEMS_COUNTER_ID, -(removed as isize));
            if table.is_decentralized_ctrs() {
                for (index, count) in per_lock.into_iter().enumerate() {
                    table.stripes[index]
                        .nitems
                        .fetch_add(count, Ordering::Relaxed);
                }
            }
        }
        table.add_object_memory(memory_delta);
        Ok((end?, changed))
    }

    /// Attempt to shrink after a completed `select_delete` traversal.
    // Port of erts/emulator/beam/erl_db_hash.c (select_delete_on_loop_ended), OTP-29.1.1.
    pub(super) fn shrink_after_select_delete(&mut self, keypos: usize, fixed: bool, hash: u64) {
        match self {
            Self::FineLocked(table) => {
                let nitems = if table.is_decentralized_ctrs() {
                    let stripe = table.stripe_index(hash as usize);
                    let _guard = table.stripes[stripe].buckets.read();
                    table.estimated_items(hash)
                } else {
                    table.estimated_items(hash)
                };
                table.shrink_after_delete_shared(nitems, fixed);
            }
            Self::Exclusive(table) => table.shrink_after_delete(keypos, fixed),
        }
    }
}

impl HashStorage {
    /// Port of erts/emulator/beam/erl_db_hash.c, OTP-29.1.1.
    pub(super) fn is_valid_slot(&self, slot: usize) -> bool {
        slot <= self.nactive()
    }

    /// Port of erts/emulator/beam/erl_db_hash.c, OTP-29.1.1.
    pub(super) fn slot_for_key(&self, key: Term) -> usize {
        self.slot_index(Self::make_hash(key))
    }

    /// Objects of one slot in traversal order, optionally with fixed-table pseudo-deleted ones.
    ///
    /// Port of erts/emulator/beam/erl_db_hash.c (db_next_hash), OTP-29.1.1: a
    /// traversal step only walks the key's own bucket and the following buckets, never the
    /// whole table.
    pub(super) fn try_with_slot_ordered<E>(
        &self,
        slot: usize,
        with_deleted: bool,
        mut visit: impl FnMut(&StoredTerm, bool) -> Result<(), E>,
    ) -> Result<(), E> {
        self.with_bucket(slot, |bucket| {
            for node in (RawHashIter {
                next: bucket.head.as_deref(),
            }) {
                let deleted = node.prefix.pseudo_deleted();
                if with_deleted || !deleted {
                    visit(node, deleted)?;
                }
            }
            Ok(())
        })
        .unwrap_or(Ok(()))
    }

    /// Visit consecutive buckets assigned to one lock, keeping its read guard until the
    /// traversal leaves that stripe or stops at a bucket boundary.
    // Port of erts/emulator/beam/erl_db_hash.c (match_traverse, next_slot), OTP-29.1.1.
    #[inline(always)]
    pub(super) fn match_traverse_read(
        &self,
        from: usize,
        key_slots: Option<&[usize]>,
        iterations: isize,
        full: impl Fn() -> bool,
        mut visit: impl FnMut(&StoredTerm) -> Result<(), EtsError>,
    ) -> Result<HashScanEnd, EtsError> {
        match_traverse(from, key_slots, iterations, |traversal| {
            let buckets = self.stripes[self.stripe_index(traversal.slot)]
                .buckets
                .read();
            traversal.stripe(&self.nactive, self.nlocks, |slot| {
                let mut visited = 0;
                for node in (HashIter {
                    next: buckets[slot >> self.lock_shift].head.as_deref(),
                }) {
                    visit(node)?;
                    visited += 1;
                }
                Ok((visited, full()))
            })
        })
    }

    /// First live object of the first non-empty slot at or after `slot`, in traversal order.
    pub(super) fn with_first_from_slot<R>(
        &self,
        slot: usize,
        mut visit: impl FnMut(&StoredTerm) -> R,
    ) -> Option<R> {
        for slot in slot..self.nactive() {
            if let Some(Some(result)) = self.with_bucket(slot, |bucket| {
                HashIter {
                    next: bucket.head.as_deref(),
                }
                .next()
                .map(|node| visit(node))
            }) {
                return Some(result);
            }
        }
        None
    }

    /// Port of erts/emulator/beam/erl_db_hash.c, OTP-29.1.1.
    fn ensure_slot(&mut self) {
        let nactive = self.nactive();
        let nslots = self.nslots.load(Ordering::Relaxed);
        if nactive == nslots {
            let start = nslots;
            let end = start + EXT_SEGMENT;
            for (index, stripe) in self.stripes.iter_mut().enumerate() {
                stripe
                    .buckets
                    .get_mut()
                    .extend_range(start, end, index, self.nlocks);
            }
            self.nslots.fetch_add(EXT_SEGMENT, Ordering::Relaxed);
        }
    }

    /// Port of erts/emulator/beam/erl_db_hash.c (grow), OTP-29.1.1.
    #[inline]
    pub(super) fn maybe_grow(&mut self, fixed: bool, _keypos: usize) {
        if fixed || self.size() <= self.nactive() {
            return;
        }
        self.ensure_slot();
        let old_active = self.nactive();
        let old_mask = self.szm.load(Ordering::Relaxed);
        let source = if old_active <= old_mask {
            old_active & (old_mask >> 1)
        } else {
            self.szm.store((old_mask << 1) | 1, Ordering::Relaxed);
            0
        };
        let new_slot = old_active;
        self.nactive.store(old_active + 1, Ordering::Release);
        let mask = self.szm.load(Ordering::Relaxed);
        let mut current = self.segment_bucket_mut(source).head.take();
        if current.is_none() {
            return;
        }
        let mut keep_head = None;
        let mut moved_head = None;
        let mut keep_tail = &mut keep_head;
        let mut moved_tail = &mut moved_head;
        while let Some(mut node) = current {
            current = node.prefix.next.take();
            if node.prefix.hvalue() as usize & mask == new_slot {
                *moved_tail = Some(node);
                moved_tail = &mut moved_tail.as_mut().unwrap().prefix.next;
            } else {
                *keep_tail = Some(node);
                keep_tail = &mut keep_tail.as_mut().unwrap().prefix.next;
            }
        }
        self.segment_bucket_mut(source).head = keep_head;
        self.segment_bucket_mut(new_slot).head = moved_head;
    }

    /// Port of erts/emulator/beam/erl_db_hash.c, OTP-29.1.1.
    fn shrink_limit(&self) -> usize {
        let nslots = self.nslots.load(Ordering::Relaxed);
        if nslots < 4352 {
            0
        } else {
            (nslots - EXT_SEGMENT) / 2
        }
    }

    /// Port of erts/emulator/beam/erl_db_hash.c (shrink), OTP-29.1.1.
    fn shrink(&mut self, fixed: bool) {
        let nactive = self.nactive();
        if nactive <= FIRST_SEGMENT {
            return;
        }
        let source = nactive - 1;
        let mask = self.szm.load(Ordering::Relaxed) >> 1;
        let destination = source & mask;
        // The caller owns the table lock, the equivalent of WLOCK_HASH before IS_FIXED.
        if fixed {
            return;
        }
        self.nactive.store(source, Ordering::Release);
        if destination == 0 {
            self.szm.store(mask, Ordering::Relaxed);
        }
        let mut source_head = self.segment_bucket_mut(source).head.take();
        if let Some(mut head) = source_head.take() {
            let mut tail = &mut head;
            while tail.prefix.next.is_some() {
                tail = tail.prefix.next.as_mut().unwrap();
            }
            tail.prefix.next = self.segment_bucket_mut(destination).head.take();
            let (joined, memory_delta) = purge_pseudo_deleted(Some(head));
            self.segment_bucket_mut(destination).head = joined;
            self.add_object_memory(memory_delta);
        }
        let nslots = self.nslots.load(Ordering::Relaxed);
        if nslots - source >= EXT_SEGMENT {
            let nslots = self.nslots.fetch_sub(EXT_SEGMENT, Ordering::Relaxed) - EXT_SEGMENT;
            for (index, stripe) in self.stripes.iter_mut().enumerate() {
                stripe
                    .buckets
                    .get_mut()
                    .shrink_to(stripe_bucket_count_before(nslots, index, self.nlocks));
            }
        }
    }

    /// Port of erts/emulator/beam/erl_db_hash.c, OTP-29.1.1.
    pub(super) fn shrink_after_delete(&mut self, _keypos: usize, fixed: bool) {
        for _ in 0..5 {
            if self.size() >= self.shrink_limit() || self.nactive() <= FIRST_SEGMENT {
                break;
            }
            self.shrink(fixed);
            if fixed {
                break;
            }
        }
    }
}

/// The bucket walk of `db_put_hash`: whether the object was accepted and whether it added an
/// item to the count.
// Port of erts/emulator/beam/erl_db_hash.c (db_put_hash), OTP-29.1.1.
fn put_in_bucket(
    bucket: &mut HashBucket,
    mut object: HashDbTerm,
    table_type: TableType,
    keypos: usize,
    new_only: bool,
) -> (bool, bool, isize, usize) {
    let hvalue = object.prefix.hvalue();
    let key = object.key(keypos);
    let has_key =
        |node: &HashNode| node.prefix.hvalue() == hvalue && exact_key(node.key(keypos), key);
    let mut link = &mut bucket.head;
    let mut extra_reds = 0;
    while link.as_ref().is_some_and(|node| !has_key(node)) {
        link = &mut link.as_mut().unwrap().prefix.next;
    }
    if table_type == TableType::Set
        && let Some(node) = link.as_mut()
    {
        if new_only && !node.prefix.pseudo_deleted() {
            return (false, false, 0, 0);
        }
        let revived = node.prefix.pseudo_deleted();
        let memory_delta = object.db_size_words() as isize
            - if revived {
                0
            } else {
                node.db_size_words() as isize
            };
        object.prefix.next = node.prefix.next.take();
        *link = Some(object);
        return (true, revived, memory_delta, 0);
    }
    if new_only {
        // key_clash_fail: only pseudo-deleted nodes of the key may be present; the new object
        // never revives one of them.
        let mut node = link.as_deref();
        while let Some(current) = node.filter(|node| has_key(node)) {
            if !current.prefix.pseudo_deleted() {
                return (false, false, 0, 0);
            }
            node = current.prefix.next.as_deref();
        }
    } else if table_type == TableType::Bag {
        let mut cursor = &mut *link;
        let mut at_group_head = true;
        let mut revived = None;
        let mut memory_delta = 0;
        while let Some(node) = cursor.as_deref_mut().filter(|node| has_key(node)) {
            if node.exact_eq_stored(&object) {
                if !node.prefix.pseudo_deleted() {
                    return (true, false, 0, extra_reds);
                }
                memory_delta = object.db_size_words() as isize;
                node.prefix.set_pseudo_deleted(false);
                if at_group_head {
                    return (true, true, memory_delta, extra_reds);
                }
                // Move to the head of the key's run to preserve key insertion order.
                let mut node = cursor.take().unwrap();
                *cursor = node.prefix.next.take();
                revived = Some(node);
                break;
            }
            cursor = &mut cursor.as_mut().unwrap().prefix.next;
            at_group_head = false;
            extra_reds += 1;
        }
        if let Some(mut node) = revived {
            node.prefix.next = link.take();
            *link = Some(node);
            return (true, true, memory_delta, extra_reds);
        }
    }
    let memory_delta = object.db_size_words() as isize;
    object.prefix.next = link.take();
    *link = Some(object);
    (true, true, memory_delta, extra_reds)
}

/// Insert a source term at the point where erts receives the caller's heap object.
// Port of erts/emulator/beam/erl_db_hash.c (db_put_hash), OTP-29.1.1.
fn put_term_in_bucket(
    bucket: &mut HashBucket,
    term: Term,
    key: Term,
    hvalue: u64,
    options: SourceInsertOptions,
) -> Result<(bool, bool, isize, usize), EtsError> {
    let has_key = |node: &HashNode| {
        node.prefix.hvalue() == hvalue && exact_key(node.key(options.keypos), key)
    };
    let mut link = &mut bucket.head;
    while link.as_ref().is_some_and(|node| !has_key(node)) {
        link = &mut link.as_mut().unwrap().prefix.next;
    }

    if options.table_type == TableType::Set
        && let Some(node) = link.as_mut()
    {
        if options.new_only && !node.prefix.pseudo_deleted() {
            return Ok((false, false, 0, 0));
        }
        let revived = node.prefix.pseudo_deleted();
        let old_words = node.db_size_words();
        // replace_dbterm: the stored term is rewritten in the existing block.
        StoredTerm::replace_from_input(
            node,
            term,
            options.compressed,
            options.keypos,
            options.prefix_words,
        )?;
        node.prefix.set_hvalue(hvalue);
        node.prefix.set_pseudo_deleted(false);
        let memory_delta =
            node.db_size_words() as isize - if revived { 0 } else { old_words as isize };
        return Ok((true, revived, memory_delta, 0));
    }

    if options.new_only {
        // key_clash_fail accepts only a key run containing pseudo-deleted rows.
        let mut node = link.as_deref();
        while let Some(current) = node.filter(|node| has_key(node)) {
            if !current.prefix.pseudo_deleted() {
                return Ok((false, false, 0, 0));
            }
            node = current.prefix.next.as_deref();
        }
    } else if options.table_type == TableType::Bag {
        let mut cursor = &mut *link;
        let mut at_group_head = true;
        let mut revived = None;
        let mut memory_delta = 0;
        while let Some(node) = cursor.as_deref_mut().filter(|node| has_key(node)) {
            if node.exact_eq_input(term) {
                if !node.prefix.pseudo_deleted() {
                    return Ok((true, false, 0, 0));
                }
                memory_delta = node.db_size_words() as isize;
                node.prefix.set_pseudo_deleted(false);
                if at_group_head {
                    return Ok((true, true, memory_delta, 0));
                }
                let mut node = cursor.take().unwrap();
                *cursor = node.prefix.next.take();
                revived = Some(node);
                break;
            }
            cursor = &mut cursor.as_mut().unwrap().prefix.next;
            at_group_head = false;
        }
        if let Some(mut node) = revived {
            node.prefix.next = link.take();
            *link = Some(node);
            return Ok((true, true, memory_delta, 0));
        }
    }

    let mut object = StoredTerm::copy_for_table::<crate::HashPrefix>(
        term,
        options.compressed,
        options.keypos,
        options.prefix_words,
    )?;
    object.prefix.set_hvalue(hvalue);
    let memory_delta = object.db_size_words() as isize;
    object.prefix.next = link.take();
    *link = Some(object);
    Ok((true, true, memory_delta, 0))
}

/// The bucket walk of `db_erase_hash`; returns the number of items removed from the count.
// Port of erts/emulator/beam/erl_db_hash.c (db_erase_hash), OTP-29.1.1.
fn erase_in_bucket(
    bucket: &mut HashBucket,
    hvalue: u64,
    keypos: usize,
    key: Term,
    mut add_fixed_deletion: impl FnMut() -> bool,
) -> (isize, isize, Option<HashDbTerm>) {
    let mut link = &mut bucket.head;
    let mut count = 0;
    let mut memory_delta = 0;
    let mut free_us = None;
    while let Some(node) = link.as_ref() {
        let pseudo_deleted = node.prefix.pseudo_deleted();
        let same_live_key =
            !pseudo_deleted && node.prefix.hvalue() == hvalue && exact_key(node.key(keypos), key);
        let db_size_words = if same_live_key {
            node.db_size_words() as isize
        } else {
            0
        };
        if same_live_key {
            count += 1;
            if count == 1 && add_fixed_deletion() {
                // Pseudo remove (no need to keep several of the same key).
                let node = link.as_mut().unwrap();
                node.prefix.set_pseudo_deleted(true);
                link = &mut node.prefix.next;
            } else {
                memory_delta -= db_size_words;
                let mut node = link.take().unwrap();
                *link = node.prefix.next.take();
                node.prefix.next = free_us.take();
                free_us = Some(node);
            }
            continue;
        }
        if count != 0 && !pseudo_deleted {
            break;
        }
        link = &mut link.as_mut().unwrap().prefix.next;
    }
    (count, memory_delta, free_us)
}

/// Release the unlinked terms after the bucket lock is released.
// Port of erts/emulator/beam/erl_db_hash.c (free_term_list), OTP-29.1.1.
fn free_term_list(mut free_us: Option<HashDbTerm>) {
    while let Some(mut node) = free_us {
        free_us = node.prefix.next.take();
        drop(node);
    }
}

/// The bucket walk of `db_erase_object_hash`.
// Port of erts/emulator/beam/erl_db_hash.c (db_erase_object_hash), OTP-29.1.1.
fn erase_object_in_bucket(
    bucket: &mut HashBucket,
    hvalue: u64,
    keypos: usize,
    key: Term,
    object: Term,
    table_type: TableType,
    mut add_fixed_deletion: impl FnMut() -> bool,
) -> (isize, isize) {
    let mut link = &mut bucket.head;
    let (mut count, mut nkeys) = (0, 0);
    let mut memory_delta = 0;
    while let Some(mut node) = link.take() {
        let same_key = node.prefix.hvalue() == hvalue && exact_key(node.key(keypos), key);
        if same_key && !node.prefix.pseudo_deleted() {
            nkeys += 1;
            if node.exact_eq_term(object) {
                count += 1;
                if nkeys == 1 && add_fixed_deletion() {
                    node.prefix.set_pseudo_deleted(true);
                    *link = Some(node);
                    link = &mut link.as_mut().unwrap().prefix.next;
                } else {
                    memory_delta -= node.db_size_words() as isize;
                    *link = node.prefix.next.take();
                }
                if table_type == TableType::DuplicateBag {
                    continue;
                }
                break;
            }
        } else if count != 0 && !node.prefix.pseudo_deleted() {
            *link = Some(node);
            break;
        }
        *link = Some(node);
        link = &mut link.as_mut().unwrap().prefix.next;
    }
    (count, memory_delta)
}

/// The bucket walk of `db_take_hash`: the objects of the first live key and the number of
/// nodes removed from the count.
// Port of erts/emulator/beam/erl_db_hash.c (db_take_hash), OTP-29.1.1.
fn take_in_bucket<H: HeapAlloc>(
    bucket: &mut HashBucket,
    hvalue: u64,
    keypos: usize,
    key: Term,
    table_type: TableType,
    dst: &mut H,
    mut add_fixed_deletion: impl FnMut() -> bool,
) -> Result<(Vec<Term>, isize, isize), EtsError> {
    let multi = matches!(table_type, TableType::Bag | TableType::DuplicateBag);
    let has_key =
        |node: &HashNode| node.prefix.hvalue() == hvalue && exact_key(node.key(keypos), key);
    let mut values = Vec::new();
    // The first live node, then (bag types) every following node of the same key:
    // get_term_list's `bend` also spans pseudo-deleted ones, which are counted below.
    let mut link = &mut bucket.head;
    while link
        .as_ref()
        .is_some_and(|node| node.prefix.pseudo_deleted() || !has_key(node))
    {
        link = &mut link.as_mut().unwrap().prefix.next;
    }
    let mut count = 0;
    let mut memory_delta = 0;
    while let Some(mut node) = link.take() {
        if !node.prefix.pseudo_deleted() {
            values.push(node.copy_out(dst)?);
        }
        count += 1;
        // Pseudo remove only the first node (no need to keep several of the same key).
        if count == 1 && add_fixed_deletion() {
            node.prefix.set_pseudo_deleted(true);
            *link = Some(node);
            link = &mut link.as_mut().unwrap().prefix.next;
        } else {
            memory_delta -= node.db_size_words() as isize;
            *link = node.prefix.next.take();
        }
        if !multi || !link.as_ref().is_some_and(|next| has_key(next)) {
            break;
        }
    }
    if multi {
        values.reverse();
    }
    Ok((values, count, memory_delta))
}

#[inline]
fn exact_key(left: Term, right: Term) -> bool {
    arinsal_term::exact_eq(left, right)
}

/// Bucket storage detached from a table, released incrementally.
pub struct HashGarbage {
    segments: Vec<Vec<HashBucket>>,
}

impl HashGarbage {
    /// Release up to `reds` reductions of work. Returns whether everything is done.
    ///
    /// Port of erts/emulator/beam/erl_db_hash.c (db_free_table_continue_hash), OTP-29.1.1.
    pub(super) fn step(&mut self, reds: &mut isize) -> bool {
        while let Some(mut segment) = self.segments.pop() {
            let mut records = 0isize;
            for bucket in segment.iter_mut() {
                let mut node = bucket.head.take();
                while let Some(mut current) = node {
                    node = current.prefix.next.take();
                    records += 1;
                }
            }
            *reds -= (EXT_SEGMENT / 64) as isize + records;
            if *reds < 0 {
                return false;
            }
        }
        true
    }
}

#[cfg(test)]
mod concurrent_tests {
    use super::*;

    #[test]
    fn unfix_restores_and_restarts_a_fixdel_tail() {
        let mut storage = HashStorage::new(WriteConcurrency::Disabled, false, false);
        assert!(!add_fixed_deletion(
            &storage.fixdel,
            &storage.counters,
            0,
            || 1,
            1,
        ));
        assert_eq!(storage.object_memory_words(), 0);

        assert!(add_fixed_deletion(
            &storage.fixdel,
            &storage.counters,
            0,
            || 1,
            0,
        ));
        storage.unfix(|| true);
        assert_eq!(storage.object_memory_words(), FIXDEL_SIZE_WORDS);

        let mut checks = 0;
        storage.unfix(|| {
            checks += 1;
            checks == 1
        });
        assert_eq!(storage.object_memory_words(), 0);
        assert!(storage.fixdel.head_mut().is_none());
    }
}
