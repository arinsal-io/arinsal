//! ETS hash storage with OTP's segmented linear-hash directory.
//! Port of erts/emulator/beam/erl_db_hash.c, OTP-29.1.1.

mod traverse;
pub(super) use self::delete::{db_erase_hash, db_erase_object_hash, db_take_hash};
pub(super) use self::free_table::{
    db_delete_all_objects_get_nitems_from_holder_hash, db_delete_all_objects_hash,
    db_free_empty_table_hash, db_free_table_continue_hash,
};
pub(super) use self::info::{db_foreach_offheap_hash, db_print_hash};
pub(super) use self::insert::{db_put_dbterm_hash, db_put_hash};
pub(super) use self::iterate::{
    db_first_hash, db_first_lookup_hash, db_next_hash, db_next_lookup_hash, db_raw_first_hash,
    db_raw_next_hash, db_slot_hash,
};
pub(super) use self::lockless::{
    db_get_element_hash_lockless, db_get_hash_lockless, db_member_hash_lockless,
};
pub(super) use self::lookup::{
    db_get_binary_info_hash, db_get_element_hash, db_get_hash, db_member_hash,
};
pub(super) use self::update_dbterm::{
    HashDbHandle, db_finalize_dbterm_hash, db_lookup_dbterm_hash,
};
use crate::db::dbterm::raw_lockless::{HashWriter, Sections};
use crate::db::flxctr::FlxCtr;
use crate::db::raw::FixedDeletions;
use crate::db::raw::hash_table::{
    DB_HASH_LOCK_CNT, EXT_SEGSZ as EXT_SEGMENT, FIRST_SEGSZ as FIRST_SEGMENT, HashLocks,
    HashWriteLock, LCK_AUTO_DEFAULT_NUMBER_OF_LOCKS, NLOCKS_WITH_ITEM_COUNTERS, Segtab,
};
use crate::db::{DB_FINE_LOCKED, DB_FINE_LOCKED_AUTO, DB_FREQ_READ, HashDbTerm};
use arinsal_term::{Term, global_atoms, internal_hash};
use std::sync::atomic::{AtomicUsize, Ordering};

/// Port of erts/emulator/beam/erl_term_hashing.c (make_internal_hash), OTP-29.1.1.
/// The scalar path avoids constructing the term-walk stack for immediate integers.
// MAKE_HASH is a macro in erl_db_hash.c.
#[inline(always)]
pub(super) fn ets_hash(term: Term) -> u64 {
    if let Some(atom) = term.as_atom() {
        // Port of erl_db_hash.c (MAKE_HASH atom fast path), OTP-29.1.1.
        return global_atoms().hvalue(atom) >> 1;
    }
    if term.as_small().is_some() {
        // Port of crates/term/src/internal_hash.rs:74-75 fast path, OTP-29.1.1.
        return mix64(term.tagged_word()) >> 1;
    }
    internal_hash(term) >> 1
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
pub(super) type HashNode = crate::db::dbterm::Node<crate::db::dbterm::HashPrefix>;

/// Port of the bucket head in `struct segment` in erl_db_hash.c.
#[derive(Default)]
pub(super) struct HashBucket {
    pub(super) head: Option<HashDbTerm>,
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

// WLOCK_HASH borrows a stripe under LCK_WRITE_REC, or uses the table write lock already held.
pub(super) enum HashTableWrite<'a> {
    FineLocked(&'a HashStorage, HashWriter<'a>, Option<&'a AtomicUsize>),
    Exclusive(&'a mut HashStorage, HashWriter<'a>),
}

enum WriteSlots<'a> {
    FineLocked(&'a Segtab, Option<&'a AtomicUsize>),
    Exclusive(&'a mut Segtab),
}

enum LockedSlots<'a> {
    FineLocked(&'a Segtab, HashWriteLock<'a>),
    Exclusive(&'a mut Segtab),
}

impl WriteSlots<'_> {
    #[inline(always)]
    fn lock<'a>(
        &'a mut self,
        locks: &'a HashLocks,
        slot: usize,
        fixed: impl FnOnce() -> bool,
    ) -> LockedSlots<'a> {
        match self {
            Self::FineLocked(dir, state) => {
                LockedSlots::FineLocked(dir, locks.write(slot, *state, fixed))
            }
            Self::Exclusive(dir) => LockedSlots::Exclusive(dir),
        }
    }
}

impl LockedSlots<'_> {
    #[inline(always)]
    fn bucket(&mut self, slot: usize) -> &mut HashBucket {
        match self {
            Self::FineLocked(dir, lock) => dir.bucket_mut(slot, lock),
            Self::Exclusive(dir) => dir.bucket_exclusive(slot),
        }
    }
}

impl HashTableWrite<'_> {
    /// `tb->common.counters`.
    fn common_counters(&self) -> HashWriter<'_> {
        match self {
            Self::FineLocked(_, counters, _) | Self::Exclusive(_, counters) => *counters,
        }
    }

    fn with_slots<R>(
        &mut self,
        f: impl FnOnce(
            WriteSlots<'_>,
            &AtomicUsize,
            &HashLocks,
            &FixedDeletions,
            &Sections,
            HashWriter<'_>,
        ) -> R,
    ) -> R {
        match self {
            Self::FineLocked(table, counters, state) => f(
                WriteSlots::FineLocked(&table.segtab, *state),
                &table.nactive,
                &table.locks,
                &table.fixdel,
                &table.sections,
                *counters,
            ),
            Self::Exclusive(table, counters) => f(
                WriteSlots::Exclusive(&mut table.segtab),
                &table.nactive,
                &table.locks,
                &table.fixdel,
                &table.sections,
                *counters,
            ),
        }
    }
}

/// Port of erts/emulator/beam/erl_db_hash.c, OTP-29.1.1.
// The members in front of `segtab` are the ones that `DbTableRelease` overlays while a lookup
// that found the table before its deletion can still load the others.
#[repr(C)]
pub(super) struct HashStorage {
    locks: HashLocks,
    shrink_limit: AtomicUsize,
    segtab: Segtab,
    pub(super) nactive: AtomicUsize,
    szm: AtomicUsize,
    /// erts `tb->is_resizing`: at most one thread grows or shrinks the table at a time, and a
    /// thread that finds it set does not wait. The same word counts the changes that a lookup
    /// without a lock must not run into.
    sections: Sections,
    nslots: AtomicUsize,
    /// erts `tb->fixdel`: the buckets that hold pseudo-deleted nodes, so the last unfix purges
    /// those buckets instead of walking the whole table.
    fixdel: FixedDeletions,
}

const _: () = assert!(
    size_of::<AtomicUsize>() + std::mem::offset_of!(HashStorage, segtab)
        >= size_of::<arinsal_thr_progress::ErtsThrPrgrLaterOp>()
);

impl HashStorage {
    /// The `DbTableHash` member as allocated, before `db_create_hash` initializes it in place.
    pub(super) fn new() -> Self {
        Self {
            segtab: Segtab::new(),
            locks: HashLocks::none(),
            nactive: AtomicUsize::new(0),
            szm: AtomicUsize::new(0),
            nslots: AtomicUsize::new(0),
            shrink_limit: AtomicUsize::new(0),
            sections: Sections::new(),
            fixdel: FixedDeletions::new(),
        }
    }

    /// Initialize the member at its final address in the table allocation.
    // Port of erts/emulator/beam/erl_db_hash.c (db_create_hash), OTP-29.1.1.
    pub(super) fn db_create_hash(&mut self, counters: &FlxCtr, r#type: u32, nlocks: usize) {
        let nlocks = if r#type & DB_FINE_LOCKED == 0 {
            // Used as the slot increment even without fine locking.
            1
        } else if r#type & DB_FINE_LOCKED_AUTO != 0 {
            LCK_AUTO_DEFAULT_NUMBER_OF_LOCKS
        } else {
            let nlocks = if nlocks == 0 {
                DB_HASH_LOCK_CNT
            } else {
                nlocks
            };
            // Round down to a power of two.
            (1 << (usize::BITS - nlocks.leading_zeros() - 1)).max(NLOCKS_WITH_ITEM_COUNTERS)
        };
        self.segtab.init_in_place(counters);
        let mut nslots = FIRST_SEGMENT;
        while nlocks > nslots {
            self.segtab.alloc_seg(counters, nslots);
            nslots += EXT_SEGMENT;
        }
        self.locks = HashLocks::new(counters, nlocks, r#type & DB_FREQ_READ != 0);
        self.nactive.store(nslots, Ordering::Relaxed);
        self.szm
            .store(nslots.next_power_of_two() - 1, Ordering::Relaxed);
        self.set_nslots(counters, nslots);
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
        ets_hash(term)
    }

    /// Port of erts/emulator/beam/erl_db_hash.c, OTP-29.1.1.
    pub(super) fn lock_count(&self) -> usize {
        self.locks.count()
    }

    #[inline]
    pub(super) fn nactive(&self) -> usize {
        self.nactive.load(Ordering::Acquire)
    }

    #[inline]
    fn segment_bucket_mut(&mut self, slot: usize) -> &mut HashBucket {
        self.segtab.bucket_exclusive(slot)
    }

    /// Hold the bucket's hash stripe while its borrowed terms are consumed.
    // Port of erts/emulator/beam/erl_db_hash.c (RLOCK_HASH), OTP-29.1.1.
    fn with_bucket<R>(&self, slot: usize, visit: impl FnOnce(&HashBucket) -> R) -> Option<R> {
        let lock = self.locks.read(slot);
        (slot < self.nactive()).then(|| visit(self.segtab.bucket(slot, &lock)))
    }

    /// [`Self::with_bucket`] of a table `is_thread_safe` exempts from `RLOCK_HASH`.
    fn with_bucket_rlock<R>(
        &self,
        slot: usize,
        thread_safe: bool,
        visit: impl FnOnce(&HashBucket) -> R,
    ) -> Option<R> {
        if !thread_safe {
            return self.with_bucket(slot, visit);
        }
        let lock = self.locks.read_thread_safe(slot);
        (slot < self.nactive()).then(|| visit(self.segtab.bucket(slot, &lock)))
    }

    /// Keep the key's write stripe held through the complete bucket mutation.
    // Port of erts/emulator/beam/erl_db_hash.c (WLOCK_HASH), OTP-29.1.1.
    fn with_hash_bucket_mut<R>(
        &self,
        hvalue: u64,
        fixed: &AtomicUsize,
        resize_state: Option<&AtomicUsize>,
        visit: impl FnOnce(usize, &mut HashBucket) -> R,
    ) -> R {
        let mut lock = self.locks.write(hvalue as usize, resize_state, || {
            fixed.load(Ordering::Acquire) != 0
        });
        let slot = self.slot_index(hvalue);
        visit(slot, self.segtab.bucket_mut(slot, &mut lock))
    }
}

// The `db_hash` entries of `tb->common.meth`. `TableGuard::Write` is `tb->common.is_thread_safe`:
// the bucket locks of `WLOCK_HASH`/`RLOCK_HASH` are only taken under a shared table lock.

#[cfg(test)]
mod concurrent_tests;
mod delete;
mod fixed_deletions;
mod free_table;
mod info;
mod insert;
mod item_counters;
mod iterate;
mod lockless;
mod lookup;
mod resize;
mod update_dbterm;
