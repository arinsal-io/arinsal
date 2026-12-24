//! ETS hash storage with OTP's segmented linear-hash directory.
//! Port of erts/emulator/beam/erl_db_hash.c, OTP-29.1.1.

mod traverse;
use self::delete::free_term_list;
pub(super) use self::delete::{db_erase_hash, db_erase_object_hash, db_take_hash};
use self::fixed_deletions::add_fixed_deletion;
pub(super) use self::free_table::{
    db_delete_all_objects_get_nitems_from_holder_hash, db_delete_all_objects_hash,
    db_free_empty_table_hash, db_free_table_continue_hash,
};
pub(super) use self::insert::{db_put_dbterm_hash, db_put_hash};
use self::item_counters::{add_nitems, nitems_estimate};
use crate::ProcessHeap;
use crate::db::dbterm::get_term_list;
use crate::db::dbterm::raw_lockless::{
    HashWriter, RowCursor, Sections, copy_bag_elements, copy_bag_rows, copy_row_element,
    copy_set_row, held,
};
use crate::db::flxctr::FlxCtr;
use crate::db::raw::FixedDeletions;
use crate::db::raw::hash_table::{
    DB_HASH_LOCK_CNT, EXT_SEGSZ as EXT_SEGMENT, FIRST_SEGSZ as FIRST_SEGMENT, HashBp,
    HashBpReleased, HashLocks, HashReadLock, HashWriteLock, LCK_AUTO_DEFAULT_NUMBER_OF_LOCKS,
    NLOCKS_WITH_ITEM_COUNTERS, Segtab,
};
use crate::db::{
    DB_FINE_LOCKED, DB_FINE_LOCKED_AUTO, DB_FREQ_READ, DbTable, DbUpdateHandle, DbUpdateTerm,
    DbUpdateU, EtsError, HASH_DBTERM_OFFSET, HashDbTerm, StoredTerm, with_update_default,
};
use arinsal_term::{Term, global_atoms, internal_hash};
use std::mem::MaybeUninit;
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

/// What `db_lookup_dbterm_hash` did to produce the handle's record (erts `DB_NEW_OBJECT`).
#[derive(Clone, Copy, PartialEq, Eq)]
enum HashNewObject {
    No,
    /// The default was linked in as a new bucket entry.
    Appended,
    /// The default overwrote a pseudo-deleted entry of the same key.
    Revived,
}

/// `DbUpdateHandle.bp` with `u.hash.lck_ctr` and the `DB_NEW_OBJECT`/`DB_INC_TRY_GROW` flags:
/// the held bucket link of a hash table from `db_lookup_dbterm_hash` to
/// `db_finalize_dbterm_hash`. The fixation, counters and resize state are `handle->tb`'s.
// Port of erts/emulator/beam/erl_db_util.h (DbUpdateHandle) and erl_db_hash.c
// (db_lookup_dbterm_hash), OTP-29.1.1.
pub(in crate::db) struct HashDbHandle<'b> {
    bp: HashBp<'b>,
    new: HashNewObject,
}

/// The bucket walk of `db_lookup_dbterm_hash`: the link of the live record with `key`, or of
/// the `default` object linked in for it.
// Port of erts/emulator/beam/erl_db_hash.c (db_lookup_dbterm_hash), OTP-29.1.1.
#[allow(clippy::too_many_arguments)]
#[inline(always)]
fn lookup_dbterm_link<'x>(
    bucket: &'x mut HashBucket,
    locks: &HashLocks,
    key: Term,
    hash: u64,
    tb: &DbTable,
    default: Option<Term>,
    heap: &mut ProcessHeap,
) -> Result<Option<(&'x mut Option<HashDbTerm>, HashNewObject)>, EtsError> {
    let keypos = tb.keypos();
    let mut link = &mut bucket.head;
    while link
        .as_ref()
        .is_some_and(|node| node.prefix.hvalue() != hash || !exact_key(node.key(keypos), key))
    {
        link = &mut link.as_mut().expect("the current hash link").prefix.next;
    }
    let new = if link
        .as_ref()
        .is_some_and(|node| !node.prefix.pseudo_deleted())
    {
        if tb.common().lookups_run_beside() {
            HashWriter::new(tb.common()).begin_update(link, keypos);
        }
        HashNewObject::No
    } else {
        let Some(default) = default else {
            return Ok(None);
        };
        link_default(link, locks, (key, hash), tb, default, heap)?
    };
    Ok(Some((link, new)))
}

/// The `obj` branch of `db_lookup_dbterm_hash`: the default with `key` put in replaces the
/// pseudo-deleted record at `link`, or is appended there.
// Port of erts/emulator/beam/erl_db_hash.c (db_lookup_dbterm_hash), OTP-29.1.1.
#[cold]
#[inline(never)]
fn link_default(
    link: &mut Option<HashDbTerm>,
    locks: &HashLocks,
    (key, hash): (Term, u64),
    tb: &DbTable,
    default: Term,
    heap: &mut ProcessHeap,
) -> Result<HashNewObject, EtsError> {
    let keypos = tb.keypos();
    let counters = HashWriter::new(tb.common());
    with_update_default(heap, keypos, key, default, |object| {
        if let Some(node) = link.as_mut()
            && !counters.concurrent()
        {
            StoredTerm::replace_from_input(&counters, node, object, tb.is_compressed(), keypos);
            node.prefix.set_pseudo_deleted(false);
            add_nitems(&counters, locks, hash, 1);
            return Ok(HashNewObject::Revived);
        }
        let mut node = StoredTerm::copy_for_table::<crate::db::HashPrefix>(
            Some(&counters),
            object,
            tb.is_compressed(),
            keypos,
        );
        node.prefix.set_hvalue(hash);
        if counters.concurrent() {
            // No reader may see the default before the update is applied to it.
            HashWriter::hold(&mut node);
        }
        if link.is_some() {
            counters.replace(link, node);
            add_nitems(&counters, locks, hash, 1);
            return Ok(HashNewObject::Revived);
        }
        HashWriter::link_in(link, node);
        Ok(HashNewObject::Appended)
    })
}

/// `db_lookup_dbterm` of `db_hash`: `WLOCK_HASH` (a no-op under the table write lock), then
/// hold the record of `key`, or of `obj` linked in when the key is absent. The stripe stays
/// locked in the handle until `db_finalize_dbterm_hash`.
// Port of erts/emulator/beam/erl_db_hash.c (db_lookup_dbterm_hash), OTP-29.1.1.
#[inline(always)]
pub(super) fn db_lookup_dbterm_hash<'h, 'o>(
    tb: &'h mut TableGuard<'_>,
    key: Term,
    obj: Option<Term>,
    heap: &mut ProcessHeap,
    handle: &'o mut MaybeUninit<DbUpdateHandle<'h>>,
) -> Result<Option<&'o mut DbUpdateHandle<'h>>, EtsError> {
    let hash = ets_hash(key);
    let (table, found) = match tb {
        TableGuard::Read(guard) => {
            let guard: &'h TableReadGuard<'_> = guard;
            let table = guard.db_table();
            let fixed = &guard.common().fix_count;
            let storage = guard.hash();
            let lock = storage
                .locks
                .write(hash as usize, guard.hash_resize_state(), || {
                    fixed.load(Ordering::Acquire) != 0
                });
            let slot = storage.slot_index(hash);
            let found = HashBp::locked(storage, &storage.segtab, slot, lock, |bucket| {
                lookup_dbterm_link(bucket, &storage.locks, key, hash, table, obj, heap)
            })?;
            (table, found)
        }
        TableGuard::Write(guard) => {
            let table = guard.db_table();
            let found = HashBp::exclusive(guard.hash_mut(), |storage| {
                let slot = storage.slot_index(hash);
                let HashStorage { segtab, locks, .. } = storage;
                lookup_dbterm_link(
                    segtab.bucket_exclusive(slot),
                    locks,
                    key,
                    hash,
                    table,
                    obj,
                    heap,
                )
            })?;
            (table, found)
        }
    };
    let Some((mut bp, new)) = found else {
        return Ok(None);
    };
    // Both the existing and new records reach Ldone in db_lookup_dbterm_hash.
    let update = DbUpdateTerm::new(bp.link().as_mut().expect("the handle holds its record"));
    Ok(Some(handle.write(DbUpdateHandle {
        tb: table,
        update,
        u: DbUpdateU::Hash(HashDbHandle { bp, new }),
    })))
}

/// `db_finalize_dbterm` of `db_hash`: account a successful update, or undo the default
/// insertion of a failed one, then `WUNLOCK_HASH` and grow or shrink the table.
// Port of erts/emulator/beam/erl_db_hash.c (db_finalize_dbterm_hash), OTP-29.1.1.
#[inline(always)]
pub(super) fn db_finalize_dbterm_hash(ok: bool, handle: &mut DbUpdateHandle<'_>) {
    let DbUpdateHandle { tb, update, u } = handle;
    let tb: &DbTable = tb;
    let DbUpdateU::Hash(handle) = u else {
        unreachable!("db_hash method on a hash table handle")
    };
    if handle.new == HashNewObject::No && !update.must_resize() {
        HashWriter::end_update(update.record().0);
        handle.bp.unlock();
        return;
    }
    handle.finalize_flags(ok, update, tb)
}

impl HashDbHandle<'_> {
    /// The `DB_NEW_OBJECT`, `DB_MUST_RESIZE` and `DB_INC_TRY_GROW` cases of
    /// `db_finalize_dbterm_hash`.
    // Port of erts/emulator/beam/erl_db_hash.c (db_finalize_dbterm_hash), OTP-29.1.1.
    #[cold]
    #[inline(never)]
    fn finalize_flags(&mut self, ok: bool, update: &mut DbUpdateTerm, tb: &DbTable) {
        if self.new != HashNewObject::No && !ok {
            // The default never was an object of the table: it stays held, so that no lookup
            // returns it, until its block is freed or written again.
            update.free_tmp();
            self.erase_new_object(tb);
            return;
        }
        if update.must_resize() {
            // The held block is replaced, so its version stays odd.
            self.finalize_resize(update, tb);
        } else {
            HashWriter::end_update(update.record().0);
        }
        update.free_tmp();
        if self.new == HashNewObject::Appended {
            self.inc_try_grow(tb);
        } else {
            self.bp.unlock();
        }
    }

    /// `DB_MUST_RESIZE`: copy the updated record into a new block of its new size.
    // Port of erts/emulator/beam/erl_db_util.c (db_finalize_resize), OTP-29.1.1.
    fn finalize_resize(&mut self, update: &mut DbUpdateTerm, tb: &DbTable) {
        let link = self.bp.link();
        let row = link.as_mut().expect("the handle holds its record");
        let hvalue = row.prefix.hvalue();
        let counters = HashWriter::new(tb.common());
        let mut replacement = update.finalize_resize(row, tb, &counters);
        replacement.prefix.set_hvalue(hvalue);
        counters.replace(link, replacement);
    }

    /// `DB_INC_TRY_GROW`: count the linked-in default, `WUNLOCK_HASH`, then grow.
    // Port of erts/emulator/beam/erl_db_hash.c (db_finalize_dbterm_hash), OTP-29.1.1.
    fn inc_try_grow(&mut self, tb: &DbTable) {
        let common = tb.common();
        let (fixed, counters) = (&common.fix_count, HashWriter::new(common));
        let (link, storage) = self.bp.parts();
        let hash = link
            .as_ref()
            .expect("the handle holds its record")
            .prefix
            .hvalue();
        add_nitems(&counters, &storage.locks, hash, 1);
        let nitems = nitems_estimate(&counters, &storage.locks, hash);
        match self.bp.release() {
            HashBpReleased::Locked(storage) => {
                storage.grow_after_insert(counters, nitems, fixed, tb.hash_resize_state())
            }
            HashBpReleased::Exclusive(storage) => {
                storage.grow_exclusive(counters, nitems, || fixed.load(Ordering::Acquire) != 0)
            }
        }
    }

    /// `DB_NEW_OBJECT` of a failed update: remove the default again (pseudo-delete it in a
    /// fixed table), `WUNLOCK_HASH`, then shrink.
    // Port of erts/emulator/beam/erl_db_hash.c (db_finalize_dbterm_hash), OTP-29.1.1.
    fn erase_new_object(&mut self, tb: &DbTable) {
        let common = tb.common();
        let (fixed, counters) = (&common.fix_count, HashWriter::new(common));
        let (link, storage) = self.bp.parts();
        let hash = link
            .as_ref()
            .expect("the handle holds its record")
            .prefix
            .hvalue();
        let fixed_count = || fixed.load(Ordering::Acquire);
        let mut free_me = None;
        if fixed_count() != 0
            && add_fixed_deletion(
                &storage.fixdel,
                &counters,
                storage.slot_index(hash),
                fixed_count,
                0,
            )
        {
            link.as_mut()
                .expect("the handle holds its record")
                .prefix
                .set_pseudo_deleted(true);
        } else {
            counters.unlink(link, &mut free_me);
        }
        if self.new == HashNewObject::Revived {
            add_nitems(&counters, &storage.locks, hash, -1);
        }
        let nitems = nitems_estimate(&counters, &storage.locks, hash);
        match self.bp.release() {
            HashBpReleased::Locked(storage) => {
                storage.shrink_after_delete_shared(counters, nitems, fixed, tb.hash_resize_state())
            }
            HashBpReleased::Exclusive(storage) => {
                storage.shrink_after_delete(counters, nitems, fixed_count() != 0)
            }
        }
        free_term_list(counters, free_me);
    }
}

/// The result of `db_calc_stats_hash`.
// Port of erts/emulator/beam/erl_db_hash.h (DbHashStats), OTP-29.1.1.
pub(super) struct DbHashStats {
    pub(super) avg_chain_len: f32,
    pub(super) std_dev_chain_len: f32,
    pub(super) std_dev_expected: f32,
    pub(super) max_chain_len: usize,
    pub(super) min_chain_len: usize,
    pub(super) kept_items: usize,
}

/// `db_print` of `db_hash`: the chain statistics and, with `show`, every bucket.
// Port of erts/emulator/beam/erl_db_hash.c (db_print_hash), OTP-29.1.1.
pub(super) fn db_print_hash(to: &mut dyn std::io::Write, show: bool, tb: &TableReadGuard<'_>) {
    use crate::erl_printf::{erts_print, erts_print_term, erts_printf_buf, erts_println};
    let storage = tb.hash();
    erts_println!(to, "Buckets: {}", storage.nactive());
    let stats = storage.db_calc_stats_hash();
    erts_println!(
        to,
        "Chain Length Avg: {:.6}",
        f64::from(stats.avg_chain_len)
    );
    erts_println!(to, "Chain Length Max: {}", stats.max_chain_len);
    erts_println!(to, "Chain Length Min: {}", stats.min_chain_len);
    erts_println!(
        to,
        "Chain Length Std Dev: {:.6}",
        f64::from(stats.std_dev_chain_len)
    );
    erts_println!(
        to,
        "Chain Length Expected Std Dev: {:.6}",
        f64::from(stats.std_dev_expected)
    );
    if tb.is_fixed() {
        erts_println!(to, "Fixed: {}", stats.kept_items);
    } else {
        erts_println!(to, "Fixed: false");
    }
    if !show {
        return;
    }
    let keypos = tb.keypos();
    let compressed = tb.db_table().is_compressed();
    for slot in 0..storage.nactive() {
        storage.with_bucket(slot, |bucket| {
            let mut list = bucket.head.as_deref();
            if list.is_none() {
                return;
            }
            erts_print!(to, "{slot}: [");
            while let Some(node) = list {
                if node.prefix.pseudo_deleted() {
                    erts_printf_buf(to, b"*");
                }
                if compressed {
                    erts_printf_buf(to, b"key=");
                    erts_print_term(to, node.key(keypos), -1);
                } else {
                    let obj = crate::db::raw::hash_table::uncompressed_dbterm_tuple(node);
                    erts_print_term(to, obj, -1);
                }
                list = node.prefix.next.as_deref();
                if list.is_some() {
                    erts_printf_buf(to, b",");
                }
            }
            erts_printf_buf(to, b"]\n");
        });
    }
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

    pub(super) fn with_objects_hash<R>(
        &self,
        hval: u64,
        visit: impl FnOnce(HashIter<'_>) -> R,
    ) -> R {
        let lock = self.locks.read(hval as usize);
        self.with_objects_locked(hval, &lock, visit)
    }

    // Port of erts/emulator/beam/erl_db_hash.c (analyze_pattern, RLOCK_HASH), OTP-29.1.1.
    pub(super) fn prefound_slot(&self, keypos: usize, key: Term) -> Option<usize> {
        let hash = Self::make_hash(key);
        let lock = self.locks.read(hash as usize);
        let slot = self.slot_index(hash);
        if self.locks.count() == 1 {
            let mut objects = HashIter {
                next: self.segtab.bucket(slot, &lock).head.as_deref(),
            };
            return objects
                .any(|node| node.prefix.hvalue() == hash && exact_key(node.key(keypos), key))
                .then_some(slot);
        }
        Some(slot)
    }

    // Port of erts/emulator/beam/erl_db_hash.c (db_get_hash, RLOCK_HASH), OTP-29.1.1.
    #[inline(always)]
    fn with_objects_locked<R>(
        &self,
        hvalue: u64,
        lock: &HashReadLock<'_>,
        visit: impl FnOnce(HashIter<'_>) -> R,
    ) -> R {
        let slot = self.slot_index(hvalue);
        visit(HashIter {
            next: self.segtab.bucket(slot, lock).head.as_deref(),
        })
    }

    pub(super) fn with_raw_objects_hash<R>(
        &self,
        hvalue: u64,
        visit: impl FnOnce(RawHashIter<'_>) -> R,
    ) -> R {
        let lock = self.locks.read(hvalue as usize);
        let slot = self.slot_index(hvalue);
        visit(RawHashIter {
            next: self.segtab.bucket(slot, &lock).head.as_deref(),
        })
    }

    /// The chain statistics of the active buckets.
    // Port of erts/emulator/beam/erl_db_hash.c (db_calc_stats_hash), OTP-29.1.1.
    pub(super) fn db_calc_stats_hash(&self) -> DbHashStats {
        let (lengths, kept_items) = self.chain_lengths();
        let sum: usize = lengths.iter().sum();
        let sq_sum: usize = lengths.iter().map(|length| length * length).sum();
        // The moments are C floats; the expected deviation is double `sqrt` stored in a float.
        let nactive = self.nactive() as f32;
        let avg_chain_len = sum as f32 / nactive;
        let std_dev_chain_len = ((sq_sum as f32 - avg_chain_len * sum as f32) / nactive).sqrt();
        let std_dev_expected =
            (f64::from(avg_chain_len) * (1.0 - 1.0 / f64::from(nactive))).sqrt() as f32;
        DbHashStats {
            avg_chain_len,
            std_dev_chain_len,
            std_dev_expected,
            max_chain_len: lengths.iter().copied().max().unwrap_or(0),
            min_chain_len: lengths.iter().copied().min().unwrap_or(0),
            kept_items,
        }
    }

    /// Chain length and number of pseudo-deleted objects of every bucket.
    // Port of erts/emulator/beam/erl_db_hash.c (db_calc_stats_hash), OTP-29.1.1.
    pub(super) fn chain_lengths(&self) -> (Vec<usize>, usize) {
        let mut kept = 0;
        // db_print_hash: "If crash dumping we set table to thread safe in order to avoid
        // taking any locks".
        let thread_safe = crate::erl_crash_dump::erts_is_crash_dumping();
        let lengths = (0..self.nactive())
            .map(|slot| {
                self.with_bucket_rlock(slot, thread_safe, |bucket| {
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
        let hash = ets_hash(key);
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
}

#[inline]
fn exact_key(left: Term, right: Term) -> bool {
    arinsal_term::exact_eq(left, right)
}

// The `db_hash` entries of `tb->common.meth`. `TableGuard::Write` is `tb->common.is_thread_safe`:
// the bucket locks of `WLOCK_HASH`/`RLOCK_HASH` are only taken under a shared table lock.
use crate::db::{TableGuard, TableReadGuard, db_key_and_objects};
use arinsal_term::{ProcessHeapHandle, TermBuilder, copy_term, exact_eq};

// Port of erts/emulator/beam/erl_db_hash.c (db_first_hash), OTP-29.1.1.
pub(super) fn db_first_hash(
    tb: &TableReadGuard<'_>,
    ret: &mut ProcessHeapHandle<'_>,
) -> Result<Option<Term>, EtsError> {
    let keypos = tb.keypos();
    Ok(tb
        .hash()
        .with_first_from_slot(0, |object| copy_term(object.key(keypos), ret)))
}

// Port of erts/emulator/beam/erl_db_hash.c (db_next_hash), OTP-29.1.1.
pub(super) fn db_next_hash(
    tb: &TableReadGuard<'_>,
    key: Term,
    ret: &mut ProcessHeapHandle<'_>,
) -> Result<Option<Term>, EtsError> {
    let storage = tb.hash();
    let keypos = tb.keypos();
    let slot = storage.slot_for_key(key);
    let mut found = false;
    let mut next = None;
    storage.try_with_slot_ordered(slot, true, |object, deleted| {
        if !found {
            found = exact_eq(object.key(keypos), key);
        } else if next.is_none() && !deleted && !exact_eq(object.key(keypos), key) {
            next = Some(copy_term(object.key(keypos), ret));
        }
        Ok::<_, EtsError>(())
    })?;
    if !found {
        return Err(EtsError::BadArg);
    }
    if let Some(next) = next {
        return Ok(Some(next));
    }
    Ok(storage.with_first_from_slot(slot + 1, |object| copy_term(object.key(keypos), ret)))
}

// Port of erts/emulator/beam/erl_db_hash.c (db_get_hash), OTP-29.1.1.
pub(super) fn db_get_hash(
    tb: &TableReadGuard<'_>,
    key: Term,
    mut ret: ProcessHeapHandle<'_>,
) -> Term {
    let keypos = tb.keypos();
    let storage = tb.hash();
    let hash = ets_hash(key);
    storage.with_objects_hash(hash, |mut objects| {
        let Some(first) = objects
            .find(|object| object.prefix.hvalue() == hash && exact_eq(key, object.key(keypos)))
        else {
            return Term::NIL;
        };
        get_term_list(first, tb.common().r#type, keypos, key, hash, &mut ret)
    })
}

// Port of erts/emulator/beam/erl_db_hash.c (db_get_element_hash, db_get_element_array),
// OTP-29.1.1: a bag conses the element of every object at the key, a set returns it.
pub(super) fn db_get_element_hash(
    tb: &TableReadGuard<'_>,
    key: Term,
    ndex: usize,
    ret: &mut ProcessHeapHandle<'_>,
) -> Result<Term, EtsError> {
    debug_assert!(ndex >= 1);
    let keypos = tb.keypos();
    let hash = ets_hash(key);
    let storage = tb.hash();
    if tb.common().r#type & crate::db::DB_SET != 0 {
        return storage.with_objects_hash(hash, |mut objects| {
            objects
                .find(|object| object.prefix.hvalue() == hash && exact_eq(object.key(keypos), key))
                .ok_or(EtsError::BadArgCause(arinsal_term::atoms::BADKEY))?
                .copy_element_out(ndex - 1, HASH_DBTERM_OFFSET, ret)
        });
    }
    let mut list = Term::NIL;
    let mut found = false;
    storage.with_objects_hash(hash, |objects| {
        for object in objects {
            if object.prefix.hvalue() == hash && exact_eq(object.key(keypos), key) {
                found = true;
                let element = object.copy_element_out(ndex - 1, HASH_DBTERM_OFFSET, ret)?;
                list = TermBuilder::new(ret).cons(element, list);
            }
        }
        Ok::<_, EtsError>(())
    })?;
    if found {
        Ok(list)
    } else {
        Err(EtsError::BadArgCause(arinsal_term::atoms::BADKEY))
    }
}

// Port of erts/emulator/beam/erl_db_hash.c (db_member_hash), OTP-29.1.1.
pub(super) fn db_member_hash(tb: &TableReadGuard<'_>, key: Term) -> bool {
    let keypos = tb.keypos();
    let hash = ets_hash(key);
    tb.hash().with_objects_hash(hash, |objects| {
        objects
            .into_iter()
            .any(|object| object.prefix.hvalue() == hash && exact_eq(object.key(keypos), key))
    })
}

/// The rows of one key in a bag that a lookup without a lock can return; a longer run is read
/// under the lock.
const LOCKLESS_BAG_ROWS: usize = 16;

/// What a lookup without a lock found for its key.
enum Found<'a> {
    /// The row of a set, or the first live row of a bag.
    Row(&'a HashNode, RowCursor),
    Absent,
}

/// The live rows of one key in a bag, in chain order.
struct BagRun<'a> {
    rows: [&'a HashNode; LOCKLESS_BAG_ROWS],
    count: usize,
}

impl HashStorage {
    /// `RLOCK_HASH` and the bucket walk of a lookup, without the lock, from the state that
    /// `Sections::begin_read` returned. `None` when a writer changed the table under the walk.
    ///
    /// A row was in the table when its link was loaded, so it is a valid answer for a set. That
    /// the key is absent is only true if no section was opened since the walk began.
    // Port of erts/emulator/beam/erl_db_hash.c (db_get_hash, get_term_list), OTP-29.1.1.
    #[inline(always)]
    fn find_lockless(&self, state: u64, keypos: usize, key: Term, hash: u64) -> Option<Found<'_>> {
        let slot = self.slot_index(hash);
        let mut cursor = self
            .segtab
            .bucket_lockless(slot, || self.sections.unchanged(state))?;
        while let Some(row) = cursor.row() {
            if row.prefix.live_hvalue() == Some(hash) && exact_eq(key, row.key(keypos)) {
                return Some(Found::Row(row, cursor));
            }
            cursor = cursor.next();
        }
        self.sections.unchanged(state).then_some(Found::Absent)
    }

    /// The neighbours of the first live row of a key in a bag. `None` when a writer changed the
    /// table since `state`, or for a long run.
    #[inline(always)]
    fn bag_run<'a>(
        &self,
        state: u64,
        (first, mut cursor): (&'a HashNode, RowCursor),
        keypos: usize,
        key: Term,
        hash: u64,
    ) -> Option<BagRun<'a>> {
        let mut run = BagRun {
            rows: [first; LOCKLESS_BAG_ROWS],
            count: 1,
        };
        loop {
            cursor = cursor.next();
            let Some((row, (hvalue, deleted))) =
                cursor.row().map(|row| (row, row.prefix.shared_hvalue()))
            else {
                break;
            };
            if hvalue != hash || !exact_eq(key, row.key(keypos)) {
                break;
            }
            if !deleted {
                *run.rows.get_mut(run.count)? = row;
                run.count += 1;
            }
        }
        self.sections.unchanged(state).then_some(run)
    }
}

/// `db_get_hash` without a lock; `None` sends the caller to the locked lookup.
// Port of erts/emulator/beam/erl_db_hash.c (db_get_hash), OTP-29.1.1.
#[inline(always)]
pub(super) fn db_get_hash_lockless(
    tb: &DbTable,
    key: Term,
    mut ret: ProcessHeapHandle<'_>,
) -> Option<Term> {
    let keypos = tb.keypos();
    let hash = ets_hash(key);
    let storage = tb.hash_shared();
    let state = storage.sections.begin_read()?;
    match storage.find_lockless(state, keypos, key, hash)? {
        Found::Absent => Some(Term::NIL),
        Found::Row(row, _) if !tb.common().is_bag() => copy_set_row(row, &mut ret),
        Found::Row(row, cursor) => {
            let run = storage.bag_run(state, (row, cursor), keypos, key, hash)?;
            Some(copy_bag_rows(&run.rows[..run.count], keypos, &mut ret))
        }
    }
}

/// `db_get_element_hash` without a lock; `None` sends the caller to the locked lookup.
// Port of erts/emulator/beam/erl_db_hash.c (db_get_element_hash), OTP-29.1.1.
#[inline(always)]
pub(super) fn db_get_element_hash_lockless(
    tb: &DbTable,
    key: Term,
    ndex: usize,
    ret: &mut ProcessHeapHandle<'_>,
) -> Option<Result<Term, EtsError>> {
    let keypos = tb.keypos();
    let hash = ets_hash(key);
    let storage = tb.hash_shared();
    let state = storage.sections.begin_read()?;
    match storage.find_lockless(state, keypos, key, hash)? {
        Found::Absent => Some(Err(EtsError::BadArgCause(arinsal_term::atoms::BADKEY))),
        Found::Row(row, _) if !tb.common().is_bag() => copy_row_element(row, ndex - 1, ret),
        Found::Row(row, cursor) => {
            let run = storage.bag_run(state, (row, cursor), keypos, key, hash)?;
            copy_bag_elements(&run.rows[..run.count], ndex - 1, ret)
        }
    }
}

/// `db_member_hash` without a lock; `None` sends the caller to the locked lookup.
// Port of erts/emulator/beam/erl_db_hash.c (db_member_hash), OTP-29.1.1.
#[inline(always)]
pub(super) fn db_member_hash_lockless(tb: &DbTable, key: Term) -> Option<bool> {
    let hash = ets_hash(key);
    let storage = tb.hash_shared();
    let state = storage.sections.begin_read()?;
    match storage.find_lockless(state, tb.keypos(), key, hash)? {
        Found::Absent => Some(false),
        // A held row can be the default of an update that fails.
        Found::Row(row, _) => (!held(row)).then_some(true),
    }
}

// Port of erts/emulator/beam/erl_db_hash.c (db_slot_hash), OTP-29.1.1.
pub(super) fn db_slot_hash(
    tb: &TableReadGuard<'_>,
    slot: usize,
    ret: &mut ProcessHeapHandle<'_>,
) -> Result<Option<Term>, EtsError> {
    let storage = tb.hash();
    if !storage.is_valid_slot(slot) {
        return Err(EtsError::BadArg);
    }
    if slot == storage.nactive() {
        return Ok(None);
    }
    let keypos = tb.keypos();
    let mut objects = Vec::new();
    storage.try_with_slot_ordered(slot, false, |object, _| {
        objects.push(object.copy_out(keypos, HASH_DBTERM_OFFSET, ret)?);
        Ok::<_, EtsError>(())
    })?;
    objects.reverse();
    Ok(Some(TermBuilder::new(ret).list_from_iter(objects)))
}

// Port of erts/emulator/beam/erl_db_hash.c (db_get_binary_info_hash), OTP-29.1.1.
pub(super) fn db_get_binary_info_hash(
    tb: &TableReadGuard<'_>,
    key: Term,
    ret: &mut ProcessHeapHandle<'_>,
) -> Result<Term, EtsError> {
    let keypos = tb.keypos();
    let hash = ets_hash(key);
    let mut binaries = Vec::new();
    tb.hash().with_raw_objects_hash(hash, |objects| {
        for object in objects {
            if object.prefix.hvalue() == hash && exact_eq(object.key(keypos), key) {
                binaries.extend(object.refc_binaries(ret));
            }
        }
        Ok::<_, EtsError>(())
    })?;
    Ok(TermBuilder::new(ret).list_from_iter(binaries))
}

// Port of erts/emulator/beam/erl_db_hash.c (db_raw_first_hash), OTP-29.1.1.
pub(super) fn db_raw_first_hash(
    tb: &TableReadGuard<'_>,
    ret: &mut ProcessHeapHandle<'_>,
) -> Result<Option<Term>, EtsError> {
    Ok(tb
        .hash()
        .raw_first(tb.keypos())
        .map(|key| copy_term(key, ret)))
}

// Port of erts/emulator/beam/erl_db_hash.c (db_raw_next_hash), OTP-29.1.1.
pub(super) fn db_raw_next_hash(
    tb: &TableReadGuard<'_>,
    key: Term,
    ret: &mut ProcessHeapHandle<'_>,
) -> Result<Option<Term>, EtsError> {
    Ok(tb
        .hash()
        .raw_next(key, tb.keypos())?
        .map(|key| copy_term(key, ret)))
}

// Port of erts/emulator/beam/erl_db_hash.c (db_first_lookup_hash), OTP-29.1.1.
pub(super) fn db_first_lookup_hash(
    tb: &TableReadGuard<'_>,
    ret: &mut ProcessHeapHandle<'_>,
) -> Result<Term, EtsError> {
    let key = db_first_hash(tb, ret)?;
    db_key_and_objects(tb, key, ret)
}

// Port of erts/emulator/beam/erl_db_hash.c (db_next_lookup_hash), OTP-29.1.1.
pub(super) fn db_next_lookup_hash(
    tb: &TableReadGuard<'_>,
    key: Term,
    ret: &mut ProcessHeapHandle<'_>,
) -> Result<Term, EtsError> {
    let next = db_next_hash(tb, key, ret)?;
    db_key_and_objects(tb, next, ret)
}

// Port of erts/emulator/beam/erl_db_hash.c (db_foreach_offheap_hash), OTP-29.1.1.
pub(super) fn db_foreach_offheap_hash(tb: &TableReadGuard<'_>, func: &mut dyn FnMut(usize)) {
    let hash = tb.hash();
    let nactive = hash.nactive();
    let nslots = hash.nslots.load(Ordering::Relaxed);
    if nactive > nslots {
        debug_assert_eq!(tb.common().status.get() & crate::db::DB_PROTECTION, 0);
    }
    for slot in 0..nactive.min(nslots) {
        let lock = hash.locks.read_thread_safe(slot);
        let mut row = hash.segtab.bucket(slot, &lock).head.as_deref();
        while let Some(node) = row {
            func(node.data.first_oh());
            row = node.prefix.next.as_deref();
        }
    }
}

#[cfg(test)]
mod concurrent_tests;
mod delete;
mod fixed_deletions;
mod free_table;
mod insert;
mod item_counters;
mod resize;
