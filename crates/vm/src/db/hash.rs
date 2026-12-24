//! ETS hash storage with OTP's segmented linear-hash directory.
//! Port of erts/emulator/beam/erl_db_hash.c, OTP-29.1.1.

use crate::ProcessHeap;
use crate::db::db_alloc::erts_db_alc_mem_update;
use crate::db::dbterm::raw_lockless::{
    HashWriter, LazySection, ResizeGuard, RowCursor, Sections, copy_bag_elements, copy_bag_rows,
    copy_row_element, copy_set_row, held, relink, take_chain,
};
use crate::db::dbterm::{TmpDbTerm, db_free_term, get_term_list};
use crate::db::flxctr::FlxCtr;
use crate::db::match_spec::MatchProgram;
use crate::db::raw::hash_table::{
    DB_HASH_LOCK_CNT, EXT_SEGSZ as EXT_SEGMENT, FIRST_SEGSZ as FIRST_SEGMENT, HashBp,
    HashBpReleased, HashLocks, HashReadLock, HashWriteLock, LCK_AUTO_DEFAULT_NUMBER_OF_LOCKS,
    LCK_AUTO_MAX_LOCKS, NLOCKS_WITH_ITEM_COUNTERS, RESIZE_GROW, RESIZE_NORMAL, RESIZE_SHRINK,
    Segtab, uncompressed_dbterm_tuple,
};
use crate::db::raw::{FixedDeletionState, FixedDeletions};
use crate::db::{
    Chunk, DB_FINE_LOCKED, DB_FINE_LOCKED_AUTO, DB_FREQ_READ, DbTable, DbUpdateHandle,
    DbUpdateTerm, DbUpdateU, EtsError, HASH_DBTERM_OFFSET, HashDbTerm, HashScanEnd,
    NITEMS_COUNTER_ID, StoredTerm, TableType, with_update_default,
};
use arinsal_term::{Term, global_atoms, internal_hash};
use std::mem::MaybeUninit;
use std::sync::atomic::{AtomicUsize, Ordering};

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
                storage.maybe_grow(counters, fixed.load(Ordering::Acquire) != 0, tb.keypos())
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
                storage.shrink_after_delete(counters, tb.keypos(), fixed_count() != 0)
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

// Port of erts/emulator/beam/erl_db_hash.c (ADD_NITEMS), OTP-29.1.1.
#[inline(always)]
fn add_nitems(counters: &FlxCtr, locks: &HashLocks, hash: u64, delta: isize) {
    if counters.is_decentralized() {
        locks
            .nitems(hash as usize)
            .expect("decentralized hash counters")
            .fetch_add(delta, Ordering::Relaxed);
    }
    counters.add(NITEMS_COUNTER_ID, delta);
}

// Port of erts/emulator/beam/erl_db_hash.c (NITEMS_ESTIMATE), OTP-29.1.1.
#[inline]
fn nitems_estimate(counters: &FlxCtr, locks: &HashLocks, hash: u64) -> isize {
    if counters.is_decentralized() {
        locks
            .nitems(hash as usize)
            .expect("decentralized hash counters")
            .load(Ordering::Relaxed)
            * NLOCKS_WITH_ITEM_COUNTERS as isize
    } else {
        counters.read_centralized(NITEMS_COUNTER_ID)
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

    /// Remove pseudo-deleted objects while keeping the appropriate write lock for each bucket.
    // Port of erts/emulator/beam/erl_db_hash.c (db_unfix_table_hash), OTP-29.1.1.
    pub(super) fn unfix(&mut self, mut is_fixed: impl FnMut() -> bool) -> isize {
        self.with_slots(|mut slots, nactive, locks, fixdel, _, counters| {
            let mut work = 0;
            'restart: loop {
                let mut detached = fixdel.detach(&counters);
                while let Some(mut entry) = detached.head() {
                    loop {
                        let mut buckets = slots.lock(locks, entry.slot, &mut is_fixed);
                        if is_fixed() {
                            drop(buckets);
                            detached.set_head_state(entry);
                            fixdel.restore(detached);
                            if !is_fixed() {
                                continue 'restart;
                            }
                            return work;
                        }
                        let mut free_us = None;
                        if entry.slot < nactive.load(Ordering::Acquire) {
                            let mut link = &mut buckets.bucket(entry.slot).head;
                            while let Some(node) = link.as_mut() {
                                if node.prefix.pseudo_deleted() {
                                    counters.unlink(link, &mut free_us);
                                    work += 1;
                                } else {
                                    link =
                                        &mut link.as_mut().expect("current hash link").prefix.next;
                                }
                            }
                        }
                        drop(buckets);
                        free_term_list(counters, free_us);
                        if !entry.all || entry.slot == 0 {
                            break;
                        }
                        entry.slot -= 1;
                    }
                    detached.pop_head();
                    work += 1;
                }
                return work;
            }
        })
    }
}

// Port of erts/emulator/beam/erl_db_hash.c (grow), OTP-29.1.1.
fn split_bucket(
    counters: HashWriter<'_>,
    source: &mut HashBucket,
    destination: &mut HashBucket,
    new_slot: usize,
    mask: usize,
) {
    debug_assert!(destination.head.is_none());
    let mut link = &mut source.head;
    let mut moved = &mut destination.head;
    while let Some(node) = link.as_mut() {
        if node.prefix.pseudo_deleted() {
            let mut free_us = None;
            counters.unlink(link, &mut free_us);
            free_term_list(counters, free_us);
        } else if node.prefix.hvalue() as usize & mask == new_slot {
            let mut node = take_chain(link).expect("current bucket link");
            relink(link, take_chain(&mut node.prefix.next));
            relink(moved, Some(node));
            moved = &mut moved.as_mut().expect("the moved row").prefix.next;
        } else {
            link = &mut link.as_mut().expect("current bucket link").prefix.next;
        }
    }
}

// Port of erts/emulator/beam/erl_db_hash.c (shrink), OTP-29.1.1.
fn join_bucket(counters: HashWriter<'_>, source: Option<HashDbTerm>, destination: &mut HashBucket) {
    if source.is_none() {
        return;
    }
    let tail = take_chain(&mut destination.head);
    relink(&mut destination.head, source);
    let mut link = &mut destination.head;
    while let Some(node) = link.as_mut() {
        if node.prefix.pseudo_deleted() {
            let mut free_us = None;
            counters.unlink(link, &mut free_us);
            free_term_list(counters, free_us);
        } else {
            link = &mut link.as_mut().expect("current bucket link").prefix.next;
        }
    }
    relink(link, tail);
}

// Port of erts/emulator/beam/erl_db_hash.c (add_fixed_deletion, alloc_fixdel, link_fixdel), OTP-29.1.1.
fn add_fixed_deletion(
    fixdel: &FixedDeletions,
    counters: &FlxCtr,
    slot: usize,
    fixed_count: impl Fn() -> usize,
    fixated_by_me: usize,
) -> bool {
    fixdel.link(
        counters,
        FixedDeletionState {
            slot,
            all: false,
            trap: false,
        },
        fixed_count,
        fixated_by_me,
    )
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
    /// Try to become the one resizing thread.
    // Port of erts/emulator/beam/erl_db_hash.c (begin_resizing), OTP-29.1.1.
    fn begin_resizing(&self) -> Option<ResizeGuard<'_>> {
        self.sections.begin_resizing()
    }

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

    // Port of erts/emulator/beam/erl_db_hash.c (db_hash_adapt_number_of_locks), OTP-29.1.1.
    pub(super) fn adapt_number_of_locks(
        &mut self,
        counters: &FlxCtr,
        state: &AtomicUsize,
        fixed: bool,
        read_concurrency: bool,
    ) -> Option<HashLocks> {
        let nlocks = self.locks.count();
        let count = match state.load(Ordering::Relaxed) {
            RESIZE_NORMAL => return None,
            _ if fixed => None,
            RESIZE_GROW if self.nactive() >= 2 * nlocks => Some(2 * nlocks),
            RESIZE_SHRINK => Some(nlocks / 2),
            RESIZE_GROW => {
                self.locks.reset_stats();
                None
            }
            _ => unreachable!("invalid ETS hash lock resize state"),
        };
        let old = count.map(|count| {
            debug_assert!((NLOCKS_WITH_ITEM_COUNTERS..=LCK_AUTO_MAX_LOCKS).contains(&count));
            self.locks.replace(counters, count, read_concurrency)
        });
        if old.is_some() {
            self.calc_shrink_limit(counters, self.nslots.load(Ordering::Relaxed));
        }
        state.store(RESIZE_NORMAL, Ordering::Relaxed);
        old
    }

    #[inline]
    pub(super) fn size(&self, counters: &FlxCtr) -> usize {
        counters.read_approx(NITEMS_COUNTER_ID).max(0) as usize
    }

    // Port of erts/emulator/beam/erl_db_hash.c (get_nitems_from_locks_or_counter), OTP-29.1.1.
    pub(super) fn count_items_exclusive(&self, counters: &FlxCtr) -> usize {
        let count = if self.is_decentralized_ctrs(counters) {
            self.locks.count_items()
        } else {
            counters.read_centralized(NITEMS_COUNTER_ID)
        };
        count as usize
    }

    /// `IS_DECENTRALIZED_CTRS`.
    #[inline]
    fn is_decentralized_ctrs(&self, counters: &FlxCtr) -> bool {
        counters.is_decentralized()
    }

    /// `RESET_NITEMS`.
    pub(super) fn reset_nitems(&self, counters: &FlxCtr) {
        counters.reset(NITEMS_COUNTER_ID);
    }

    /// `ADD_NITEMS`.
    // Port of erts/emulator/beam/erl_db_hash.c (ADD_NITEMS), OTP-29.1.1.
    #[inline(always)]
    pub(super) fn add_items(&self, counters: &FlxCtr, hval: u64, delta: isize) {
        add_nitems(counters, &self.locks, hval, delta);
    }

    /// `NITEMS_ESTIMATE`.
    // Port of erts/emulator/beam/erl_db_hash.c (NITEMS_ESTIMATE), OTP-29.1.1.
    #[inline]
    fn estimated_items(&self, counters: &FlxCtr, hval: u64) -> isize {
        nitems_estimate(counters, &self.locks, hval)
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

    /// Insert a live source term while holding its bucket write lock, so that a set overwrite
    /// reuses the existing HashDbTerm block.
    // Port of erts/emulator/beam/erl_db_hash.c (db_put_hash), OTP-29.1.1.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn insert_term_shared(
        &self,
        common: &DbTableCommon,
        term: Term,
        key: Term,
        hash: u64,
        key_clash_fail: bool,
        resize_state: Option<&AtomicUsize>,
        consumed_reds_p: &mut isize,
    ) -> Result<bool, EtsError> {
        let fixed = &common.fix_count;
        let (accepted, nitems) =
            self.with_hash_bucket_mut(hash, fixed, resize_state, |_slot, bucket| {
                put_term_in_bucket(
                    bucket,
                    term,
                    key,
                    hash,
                    key_clash_fail,
                    common,
                    (&self.locks, &self.sections),
                    consumed_reds_p,
                )
            })?;
        if let Some(nitems) = nitems {
            self.grow_after_insert(HashWriter::new(common), nitems, fixed, resize_state);
        }
        Ok(accepted)
    }

    /// Exclusive-table variant of [`Self::insert_term_shared`].
    // Port of erts/emulator/beam/erl_db_hash.c (db_put_hash), OTP-29.1.1.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn insert_term_exclusive(
        &mut self,
        common: &DbTableCommon,
        term: Term,
        key: Term,
        hash: u64,
        key_clash_fail: bool,
        consumed_reds_p: &mut isize,
    ) -> Result<bool, EtsError> {
        let slot = self.slot_index(hash);
        let bucket = self.segtab.bucket_exclusive(slot);
        let (accepted, nitems) = put_term_in_bucket(
            bucket,
            term,
            key,
            hash,
            key_clash_fail,
            common,
            (&self.locks, &self.sections),
            consumed_reds_p,
        )?;
        if let Some(nitems) = nitems {
            self.grow_exclusive(HashWriter::new(common), nitems, || {
                common.fix_count.load(Ordering::Acquire) != 0
            });
        }
        Ok(accepted)
    }

    /// `insert_exclusive` with the extra hash-bag comparison reductions reported by erts.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn insert_exclusive_counted(
        &mut self,
        counters: HashWriter<'_>,
        mut object: HashDbTerm,
        hash: u64,
        table_type: TableType,
        keypos: usize,
        fixed: bool,
        new_only: bool,
    ) -> (bool, usize) {
        erts_db_alc_mem_update(&counters, 0, object.db_size_bytes());
        object.prefix.set_hvalue(hash);
        let slot = self.slot_index(hash);
        let (accepted, nitems, extra_reds) = put_in_bucket(
            self.segtab.bucket_exclusive(slot),
            object,
            table_type,
            keypos,
            new_only,
            counters,
            (&self.locks, &self.sections),
        );
        if let Some(nitems) = nitems {
            self.grow_exclusive(counters, nitems, || fixed);
        }
        (accepted, extra_reds)
    }

    /// Delete all objects at a key while holding its write stripe.
    pub(super) fn delete_key_shared(
        &self,
        counters: HashWriter<'_>,
        key: Term,
        hash: u64,
        keypos: usize,
        fixed: &AtomicUsize,
        resize_state: Option<&AtomicUsize>,
    ) {
        let (nitems, free_us) =
            self.with_hash_bucket_mut(hash, fixed, resize_state, |slot, bucket| {
                let (count, free_us) = bag_section(&self.sections, counters, || {
                    erase_in_bucket(counters, bucket, hash, keypos, key, || {
                        fixed.load(Ordering::Acquire) != 0
                            && add_fixed_deletion(
                                &self.fixdel,
                                &counters,
                                slot,
                                || fixed.load(Ordering::Acquire),
                                0,
                            )
                    })
                });
                let nitems = (count != 0).then(|| {
                    self.add_items(&counters, hash, -count);
                    self.estimated_items(&counters, hash)
                });
                (nitems, free_us)
            });
        if let Some(nitems) = nitems {
            self.shrink_after_delete_shared(counters, nitems, fixed, resize_state);
        }
        free_term_list(counters, free_us);
    }

    /// `delete_key_shared` for a table without fine-grained locks, which the caller owns.
    // Port of erts/emulator/beam/erl_db_hash.c (db_erase_hash), OTP-29.1.1.
    pub(super) fn delete_key_exclusive(
        &mut self,
        counters: HashWriter<'_>,
        key: Term,
        hash: u64,
        keypos: usize,
        fixed: bool,
    ) {
        let slot = self.slot_index(hash);
        let fixdel = &self.fixdel;
        let bucket = self.segtab.bucket_exclusive(slot);
        let (count, free_us) = bag_section(&self.sections, counters, || {
            erase_in_bucket(counters, bucket, hash, keypos, key, || {
                fixed && add_fixed_deletion(fixdel, &counters, slot, || usize::from(fixed), 0)
            })
        });
        if count != 0 {
            self.add_items(&counters, hash, -count);
            // Port of erts/emulator/beam/erl_db_hash.c (try_shrink/shrink), OTP-29.1.1.
            let nitems = self.estimated_items(&counters, hash);
            if !fixed && nitems < self.shrink_limit() as isize {
                for _ in 0..5 {
                    if nitems >= self.shrink_limit() || self.nactive() <= FIRST_SEGMENT {
                        break;
                    }
                    self.shrink(counters, false);
                }
            }
        }
        free_term_list(counters, free_us);
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn delete_object_shared(
        &self,
        counters: HashWriter<'_>,
        key: Term,
        hash: u64,
        keypos: usize,
        object: Term,
        table_type: TableType,
        (fixed, resize_state): (&AtomicUsize, Option<&AtomicUsize>),
    ) {
        let (nitems, free_us) =
            self.with_hash_bucket_mut(hash, fixed, resize_state, |slot, bucket| {
                let (count, free_us) = bag_section(&self.sections, counters, || {
                    erase_object_in_bucket(
                        counters,
                        bucket,
                        hash,
                        keypos,
                        key,
                        object,
                        table_type,
                        || {
                            fixed.load(Ordering::Acquire) != 0
                                && add_fixed_deletion(
                                    &self.fixdel,
                                    &counters,
                                    slot,
                                    || fixed.load(Ordering::Acquire),
                                    0,
                                )
                        },
                    )
                });
                let nitems = (count != 0).then(|| {
                    self.add_items(&counters, hash, -count);
                    self.estimated_items(&counters, hash)
                });
                (nitems, free_us)
            });
        free_term_list(counters, free_us);
        if let Some(nitems) = nitems {
            self.shrink_after_delete_shared(counters, nitems, fixed, resize_state);
        }
    }

    /// `delete_object_shared` for a table without fine-grained locks, which the caller owns.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn delete_object_exclusive(
        &mut self,
        counters: HashWriter<'_>,
        key: Term,
        hash: u64,
        keypos: usize,
        object: Term,
        table_type: TableType,
        fixed: bool,
    ) {
        let slot = self.slot_index(hash);
        let fixdel = &self.fixdel;
        let bucket = self.segtab.bucket_exclusive(slot);
        let (count, free_us) = bag_section(&self.sections, counters, || {
            erase_object_in_bucket(
                counters,
                bucket,
                hash,
                keypos,
                key,
                object,
                table_type,
                || fixed && add_fixed_deletion(fixdel, &counters, slot, || usize::from(fixed), 0),
            )
        });
        free_term_list(counters, free_us);
        if count != 0 {
            self.add_items(&counters, hash, -count);
            self.shrink_after_delete(counters, keypos, fixed);
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn take_shared<H: arinsal_term::HeapWithOffHeap>(
        &self,
        counters: HashWriter<'_>,
        key: Term,
        hash: u64,
        keypos: usize,
        table_type: TableType,
        (fixed, resize_state): (&AtomicUsize, Option<&AtomicUsize>),
        dst: &mut H,
    ) -> Result<Vec<Term>, EtsError> {
        let (values, nitems, free_us) =
            self.with_hash_bucket_mut(hash, fixed, resize_state, |slot, bucket| {
                let (values, count, free_us) = bag_section(&self.sections, counters, || {
                    take_in_bucket(counters, bucket, hash, keypos, key, table_type, dst, || {
                        fixed.load(Ordering::Acquire) != 0
                            && add_fixed_deletion(
                                &self.fixdel,
                                &counters,
                                slot,
                                || fixed.load(Ordering::Acquire),
                                0,
                            )
                    })
                })?;
                let nitems = (count != 0).then(|| {
                    self.add_items(&counters, hash, -count);
                    self.estimated_items(&counters, hash)
                });
                Ok::<_, EtsError>((values, nitems, free_us))
            })?;
        free_term_list(counters, free_us);
        if let Some(nitems) = nitems {
            self.shrink_after_delete_shared(counters, nitems, fixed, resize_state);
        }
        Ok(values)
    }

    /// `take_shared` for a table without fine-grained locks, which the caller owns.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn take_exclusive<H: arinsal_term::HeapWithOffHeap>(
        &mut self,
        counters: HashWriter<'_>,
        key: Term,
        hash: u64,
        keypos: usize,
        table_type: TableType,
        fixed: bool,
        dst: &mut H,
    ) -> Result<Vec<Term>, EtsError> {
        let slot = self.slot_index(hash);
        let fixdel = &self.fixdel;
        let bucket = self.segtab.bucket_exclusive(slot);
        let (values, count, free_us) = bag_section(&self.sections, counters, || {
            take_in_bucket(counters, bucket, hash, keypos, key, table_type, dst, || {
                fixed && add_fixed_deletion(fixdel, &counters, slot, || usize::from(fixed), 0)
            })
        })?;
        free_term_list(counters, free_us);
        if count != 0 {
            self.add_items(&counters, hash, -count);
            self.shrink_after_delete(counters, keypos, fixed);
        }
        Ok(values)
    }

    fn shrink_after_delete_shared(
        &self,
        counters: HashWriter<'_>,
        nitems: isize,
        fixed: &AtomicUsize,
        resize_state: Option<&AtomicUsize>,
    ) {
        // Port of erts/emulator/beam/erl_db_hash.c (try_shrink, shrink), OTP-29.1.1.
        //
        // The count goes below zero when `ets:take/2` counts pseudo-deleted objects of a fixed bag
        // again. `shrink` takes it unsigned, so that such a table never loses its last buckets.
        let nitems = nitems as usize;
        if nitems >= self.shrink_limit() || fixed.load(Ordering::Acquire) != 0 {
            return;
        }
        // `shrink` of erts takes a `UWord`: a count that went below zero (`ets:take/2` counts the
        // pseudo-deleted objects between live ones again) never shrinks the table.
        let nitems = nitems as usize;
        for _ in 0..5 {
            let Some(resize) = self.begin_resizing() else {
                break;
            };
            let old_active = self.nactive();
            if nitems >= self.shrink_limit() {
                break;
            }
            let source = old_active - 1;
            let low_mask = self.szm.load(Ordering::Relaxed) >> 1;
            let destination = source & low_mask;
            let mut lock = self.locks.write(destination, resize_state, || {
                fixed.load(Ordering::Acquire) != 0
            });
            if fixed.load(Ordering::Acquire) != 0 {
                break;
            }
            self.open_section(counters);
            let source_head = take_chain(&mut self.segtab.bucket_mut(source, &mut lock).head);
            self.nactive.store(source, Ordering::Release);
            if destination == 0 {
                self.szm.store(low_mask, Ordering::Release);
            }
            let nslots = self.nslots.load(Ordering::Relaxed);
            let removed = (nslots - source >= EXT_SEGMENT).then(|| {
                let removed = self.segtab.remove_seg_resizing(nslots, &resize);
                self.set_nslots(&counters, nslots - EXT_SEGMENT);
                removed
            });
            drop(resize);
            join_bucket(
                counters,
                source_head,
                self.segtab.bucket_mut(destination, &mut lock),
            );
            self.close_section(counters);
            drop(lock);
            if let Some(removed) = removed {
                removed.dealloc(counters, true);
            }
        }
    }

    // Port of erts/emulator/beam/erl_db_hash.c (grow), OTP-29.1.1.
    fn grow_after_insert(
        &self,
        counters: HashWriter<'_>,
        nitems: isize,
        fixed: &AtomicUsize,
        resize_state: Option<&AtomicUsize>,
    ) {
        if nitems <= self.nactive() as isize || fixed.load(Ordering::Acquire) != 0 {
            return;
        }
        // Port of erts/emulator/beam/erl_db_hash.c (db_finalize_dbterm_hash and the
        // `loop_limit` of grow), OTP-29.1.1.
        for _ in 0..5 {
            if nitems <= self.nactive() as isize
                || !self.grow_one(counters, nitems, fixed, resize_state)
            {
                break;
            }
        }
    }

    /// One bucket split; false when another thread is resizing or nothing is left to do.
    // Port of erts/emulator/beam/erl_db_hash.c (grow), OTP-29.1.1.
    fn grow_one(
        &self,
        counters: HashWriter<'_>,
        nitems: isize,
        fixed: &AtomicUsize,
        resize_state: Option<&AtomicUsize>,
    ) -> bool {
        let Some(resize) = self.begin_resizing() else {
            return false;
        };
        let old_active = self.nactive();
        if nitems <= old_active as isize {
            return false;
        }
        let old_slots = self.nslots.load(Ordering::Relaxed);
        if old_active == old_slots {
            self.segtab
                .alloc_seg_resizing(&counters, old_slots, &resize);
            self.set_nslots(&counters, old_slots + EXT_SEGMENT);
        }
        let old_mask = self.szm.load(Ordering::Relaxed);
        let (source, new_mask) = if old_active <= old_mask {
            (old_active & (old_mask >> 1), old_mask)
        } else {
            (0, (old_mask << 1) | 1)
        };
        let destination = old_active;
        let mut lock = self
            .locks
            .write(source, resize_state, || fixed.load(Ordering::Acquire) != 0);

        if fixed.load(Ordering::Acquire) != 0 {
            return false;
        }
        // The routing change and the split share the same write-lock scope.
        self.open_section(counters);
        self.nactive.store(old_active + 1, Ordering::Relaxed);
        if source == 0 {
            self.szm.store(new_mask, Ordering::Release);
        }
        drop(resize);

        let (from, to) = self.segtab.bucket_pair_mut(source, destination, &mut lock);
        split_bucket(counters, from, to, destination, new_mask);
        self.close_section(counters);
        true
    }

    /// Open a [`Sections`] section when lookups can run beside this writer.
    #[inline]
    fn open_section(&self, counters: HashWriter<'_>) {
        if counters.concurrent() {
            self.sections.open();
        }
    }

    #[inline]
    fn close_section(&self, counters: HashWriter<'_>) {
        if counters.concurrent() {
            self.sections.close();
        }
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

    /// Pseudo-delete the objects of the next buckets, until `loops` runs out.
    // Port of erts/emulator/beam/erl_db_hash.c (db_mark_all_deleted_hash), OTP-29.1.1.
    pub(super) fn mark_deleted_from(&mut self, counters: &FlxCtr, loops: &mut isize) -> bool {
        let mut state = self.fixdel.head_mut();
        if !state.is_some_and(|state| state.all && state.trap) {
            let linked = self.fixdel.link(
                counters,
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
                self.reset_nitems(counters);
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

    /// Remove pseudo-deleted nodes once the last table fixation ends.
    // Port of erts/emulator/beam/erl_db_hash.c (db_unfix_table_hash), OTP-29.1.1.
    pub(super) fn unfix(
        &mut self,
        counters: HashWriter<'_>,
        is_fixed: impl FnMut() -> bool,
    ) -> isize {
        HashTableWrite::Exclusive(self, counters).unfix(is_fixed)
    }

    /// Whether the hash table has a pending fixed-deletion chain.
    pub(super) fn has_fixed_deletions(&self) -> bool {
        !self.fixdel.is_empty()
    }

    // Port of erts/emulator/beam/erl_db_hash.c (db_free_table_continue_hash), OTP-29.1.1.
    ///
    /// The section stays open until `delete_all_objects_continue` has made the table again, and
    /// for ever when the table is deleted.
    pub(super) fn free_table_continue(&mut self, counters: HashWriter<'_>, reds: &mut isize) {
        if !self.sections.is_open() {
            self.sections.open();
        }
        let mut fixdel = self.fixdel.detach(&counters);
        while fixdel.pop_head().is_some() {
            *reds -= 1;
            if *reds < 0 {
                self.fixdel.restore(fixdel);
                return;
            }
        }
        while *self.nslots.get_mut() != 0 {
            let nslots = *self.nslots.get_mut();
            let (slots, records) = self
                .segtab
                .free_seg(nslots, *self.nactive.get_mut(), counters);
            self.set_nslots(&counters, nslots - slots);
            *reds -= (EXT_SEGMENT / 64) as isize + records;
            if *reds < 0 {
                return;
            }
        }
        std::mem::replace(&mut self.locks, HashLocks::none()).free(&counters);
    }

    // Port of erts/emulator/beam/erl_db_hash.c (db_delete_all_objects_hash), OTP-29.1.1.
    pub(super) fn delete_all_objects_continue(
        &mut self,
        counters: HashWriter<'_>,
        reds: &mut isize,
        fixed: bool,
        r#type: u32,
        resize_state: Option<&AtomicUsize>,
    ) {
        if fixed {
            const LOOPS_PER_REDUCTION: isize = 8;
            let mut loops = (*reds).max(0) * LOOPS_PER_REDUCTION;
            *reds = if self.mark_deleted_from(&counters, &mut loops) {
                loops.max(0) / LOOPS_PER_REDUCTION
            } else {
                -1
            };
            return;
        }
        self.free_table_continue(counters, reds);
        if *reds >= 0 {
            let nlocks = self.lock_count();
            self.db_create_hash(&counters, r#type, nlocks);
            self.reset_nitems(&counters);
            if let Some(state) = resize_state {
                state.store(RESIZE_NORMAL, Ordering::Relaxed);
            }
            self.sections.close();
        }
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
        let mut free_us = None;
        let mut last_pseudo_delete = usize::MAX;
        let end = self.with_slots(|mut slots, nactive, locks, fixdel, sections, counters| {
            let nlocks = locks.count();
            // The changes under one lock are one change for other processes.
            let table_section = LazySection::new(sections, counters);
            let stripes = matches!(slots, WriteSlots::FineLocked(..));
            match_traverse(from, key_slots, iterations, |traversal| {
                let mut buckets = slots.lock(locks, traversal.slot, || fixed_count() != 0);
                let stripe_section = stripes.then(|| LazySection::new(sections, counters));
                let section = stripe_section.as_ref().unwrap_or(&table_section);
                traversal.stripe(nactive, nlocks, |slot| {
                    let bucket = buckets.bucket(slot);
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
                                let pseudo_delete = fixed_count() > fixated_by_me
                                    && (slot == last_pseudo_delete
                                        || add_fixed_deletion(
                                            fixdel,
                                            &counters,
                                            slot,
                                            &fixed_count,
                                            fixated_by_me,
                                        ));
                                section.enter();
                                if pseudo_delete {
                                    last_pseudo_delete = slot;
                                    let node = link.as_mut().unwrap();
                                    node.prefix.set_pseudo_deleted(true);
                                    link = &mut node.prefix.next;
                                } else {
                                    counters.unlink(link, &mut free_us);
                                }
                                if counters.is_decentralized() {
                                    locks
                                        .nitems(slot)
                                        .expect("decentralized hash counters")
                                        .fetch_sub(1, Ordering::Relaxed);
                                }
                                counters.add(NITEMS_COUNTER_ID, -1);
                                changed += 1;
                            }
                            HashModifyAction::Replace(mut replacement) => {
                                replacement.prefix.set_hvalue(node.prefix.hvalue());
                                section.enter();
                                counters.replace(link, replacement);
                                link = &mut link.as_mut().unwrap().prefix.next;
                                changed += 1;
                            }
                        }
                        visited += 1;
                    }
                    Ok((visited, false))
                })
            })
        });
        free_term_list(self.common_counters(), free_us);
        Ok((end?, changed))
    }

    /// Attempt to shrink after a completed `select_delete` traversal.
    // Port of erts/emulator/beam/erl_db_hash.c (select_delete_on_loop_ended), OTP-29.1.1.
    pub(super) fn shrink_after_select_delete(
        &mut self,
        keypos: usize,
        fixed: &AtomicUsize,
        hash: u64,
    ) {
        match self {
            Self::FineLocked(table, counters, state) => {
                let nitems = if table.is_decentralized_ctrs(counters) {
                    let _guard = table.locks.read(hash as usize);
                    table.estimated_items(counters, hash)
                } else {
                    table.estimated_items(counters, hash)
                };
                table.shrink_after_delete_shared(*counters, nitems, fixed, *state);
            }
            Self::Exclusive(table, counters) => {
                table.shrink_after_delete(*counters, keypos, fixed.load(Ordering::Acquire) != 0)
            }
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
    // Port of erts/emulator/beam/erl_db_hash.c:1835 (match_traverse), :1973
    // (match_traverse_continue) and :539 (next_slot), OTP-29.1.1.
    #[inline(always)]
    pub(super) fn match_traverse_read(
        &self,
        common: &DbTableCommon,
        (c_p, program, pam_flags): (&mut crate::CP<'_>, &MatchProgram, u32),
        (from, key_slots): (Option<usize>, Option<&[usize]>),
        iterations: isize,
        Chunk {
            size: chunk_size,
            held: mut got,
        }: Chunk,
        mut on_match_res: impl FnMut(&mut crate::CP<'_>, Term) -> bool,
    ) -> Result<(HashScanEnd, usize), EtsError> {
        let mut end = HashScanEnd {
            iterations_left: iterations,
            trap_slot: None,
            chunk_slot: None,
        };
        let key_given = key_slots.is_some();
        let key_slots = key_slots.unwrap_or_default();
        let mut current_list_pos = 0;
        let mut slot = if key_given {
            let Some(&first) = key_slots.first() else {
                return Ok((end, got));
            };
            current_list_pos = 1;
            first
        } else {
            from.unwrap_or(0)
        };
        let mut lock = self.locks.read(slot);
        if from.is_some() && slot >= self.nactive() {
            return Err(EtsError::BadArg);
        }

        let mut current = self.segtab.bucket(slot, &lock).head.as_deref();
        if from.is_none() && !key_given {
            while current.is_none() {
                let Some(next) = self.next_slot(slot, &mut lock) else {
                    return Ok((end, got));
                };
                slot = next;
                current = self.segtab.bucket(slot, &lock).head.as_deref();
            }
        }

        let process = c_p.proc_ptr();
        let compress = common.compress;
        let keypos = common.keypos as usize;
        let mut iterations_left = iterations;
        loop {
            while let Some(node) = current {
                if !node.prefix.pseudo_deleted() {
                    let temporary = if compress {
                        Some(TmpDbTerm::new(&node.data, keypos, HASH_DBTERM_OFFSET)?)
                    } else {
                        None
                    };
                    let obj = temporary.as_ref().map_or_else(
                        || uncompressed_dbterm_tuple(node),
                        |row| row.dbterm().term(),
                    );
                    let match_res = program.db_match_dbterm_uncompressed(process, obj, pam_flags);
                    if on_match_res(c_p, match_res) {
                        got += 1;
                    }
                    drop(temporary);
                    iterations_left -= 1;
                }
                current = node.prefix.next.as_deref();
            }
            if key_given {
                drop(lock);
                let Some(&next) = key_slots.get(current_list_pos) else {
                    break;
                };
                slot = next;
                lock = self.locks.read(slot);
                current_list_pos += 1;
            } else {
                let Some(next) = self.next_slot(slot, &mut lock) else {
                    break;
                };
                slot = next;
                if chunk_size > 0 && got >= chunk_size {
                    end.chunk_slot = Some(slot);
                    break;
                }
                if iterations_left <= 0 {
                    end.trap_slot = Some(slot);
                    break;
                }
            }
            current = self.segtab.bucket(slot, &lock).head.as_deref();
        }
        end.iterations_left = iterations_left;
        Ok((end, got))
    }

    // Port of erts/emulator/beam/erl_db_hash.c:539 (next_slot), OTP-29.1.1.
    #[inline]
    fn next_slot<'a>(&'a self, slot: usize, lock: &mut HashReadLock<'a>) -> Option<usize> {
        let nlocks = self.locks.count();
        let slot = slot + nlocks;
        if slot < self.nactive() {
            return Some(slot);
        }
        lock.runlock();
        let slot = (slot + 1) & (nlocks - 1);
        if slot == 0 {
            return None;
        }
        *lock = self.locks.read(slot);
        Some(slot)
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
    fn ensure_slot(&mut self, counters: &FlxCtr) {
        let nactive = self.nactive();
        let nslots = self.nslots.load(Ordering::Relaxed);
        if nactive == nslots {
            self.segtab.alloc_seg(counters, nslots);
            self.set_nslots(counters, nslots + EXT_SEGMENT);
        }
    }

    /// Port of erts/emulator/beam/erl_db_hash.c (grow), OTP-29.1.1.
    #[inline]
    pub(super) fn maybe_grow(&mut self, counters: HashWriter<'_>, fixed: bool, _keypos: usize) {
        self.grow_exclusive(counters, self.size(&counters) as isize, || fixed);
    }

    // Port of erts/emulator/beam/erl_db_hash.c (db_put_hash, grow), OTP-29.1.1.
    fn grow_exclusive(
        &mut self,
        counters: HashWriter<'_>,
        nitems: isize,
        fixed: impl FnOnce() -> bool,
    ) {
        if nitems <= self.nactive() as isize || fixed() {
            return;
        }
        let nitems = nitems as usize;
        for _ in 0..5 {
            let old_active = self.nactive();
            if nitems <= old_active {
                break;
            }
            self.ensure_slot(&counters);
            let old_mask = self.szm.load(Ordering::Relaxed);
            let (source, mask) = if old_active <= old_mask {
                (old_active & (old_mask >> 1), old_mask)
            } else {
                (0, (old_mask << 1) | 1)
            };
            self.open_section(counters);
            self.nactive.store(old_active + 1, Ordering::Release);
            if source == 0 {
                self.szm.store(mask, Ordering::Release);
            }
            let (from, to) = self.segtab.bucket_pair_exclusive(source, old_active);
            split_bucket(counters, from, to, old_active, mask);
            self.close_section(counters);
        }
    }

    // Port of erts/emulator/beam/erl_db_hash.c (calc_shrink_limit), OTP-29.1.1.
    fn calc_shrink_limit(&self, counters: &FlxCtr, nslots: usize) {
        let sample_size_is_enough =
            !self.is_decentralized_ctrs(counters) || nslots >= 100 * NLOCKS_WITH_ITEM_COUNTERS;
        let minimum = (self.locks.count() + EXT_SEGMENT).max(FIRST_SEGMENT + 2 * EXT_SEGMENT);
        let limit = if sample_size_is_enough && nslots >= minimum {
            (nslots - EXT_SEGMENT) / 2
        } else {
            0
        };
        self.shrink_limit.store(limit, Ordering::Relaxed);
    }

    fn set_nslots(&self, counters: &FlxCtr, nslots: usize) {
        self.nslots.store(nslots, Ordering::Relaxed);
        self.calc_shrink_limit(counters, nslots);
    }

    fn shrink_limit(&self) -> usize {
        self.shrink_limit.load(Ordering::Relaxed)
    }

    /// Port of erts/emulator/beam/erl_db_hash.c (shrink), OTP-29.1.1.
    fn shrink(&mut self, counters: HashWriter<'_>, fixed: bool) {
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
        self.open_section(counters);
        self.nactive.store(source, Ordering::Release);
        if destination == 0 {
            self.szm.store(mask, Ordering::Relaxed);
        }
        let source_head = take_chain(&mut self.segtab.bucket_exclusive(source).head);
        let nslots = self.nslots.load(Ordering::Relaxed);
        let removed = (nslots - source >= EXT_SEGMENT).then(|| {
            let removed = self.segtab.remove_seg(nslots);
            self.set_nslots(&counters, nslots - EXT_SEGMENT);
            removed
        });
        join_bucket(
            counters,
            source_head,
            self.segtab.bucket_exclusive(destination),
        );
        self.close_section(counters);
        if let Some(removed) = removed {
            removed.dealloc(counters, false);
        }
    }

    /// Port of erts/emulator/beam/erl_db_hash.c, OTP-29.1.1.
    pub(super) fn shrink_after_delete(
        &mut self,
        counters: HashWriter<'_>,
        _keypos: usize,
        fixed: bool,
    ) {
        for _ in 0..5 {
            if self.size(&counters) >= self.shrink_limit() || self.nactive() <= FIRST_SEGMENT {
                break;
            }
            self.shrink(counters, fixed);
            if fixed {
                break;
            }
        }
    }
}

/// Insert a preallocated row, returning the growth estimate only for `Lnew`.
// Port of erts/emulator/beam/erl_db_hash.c (db_put_dbterm_hash), OTP-29.1.1.
fn put_in_bucket(
    bucket: &mut HashBucket,
    object: HashDbTerm,
    table_type: TableType,
    keypos: usize,
    new_only: bool,
    counters: HashWriter<'_>,
    (locks, sections): (&HashLocks, &Sections),
) -> (bool, Option<isize>, usize) {
    let hvalue = object.prefix.hvalue();
    let key = object.key(keypos);
    let has_key =
        |node: &HashNode| node.prefix.hvalue() == hvalue && exact_key(node.key(keypos), key);
    let open = || {
        if counters.concurrent() {
            sections.open();
        }
    };
    let close = || {
        if counters.concurrent() {
            sections.close();
        }
    };
    let mut link = &mut bucket.head;
    let mut extra_reds = 0;
    while link.as_ref().is_some_and(|node| !has_key(node)) {
        link = &mut link.as_mut().unwrap().prefix.next;
    }
    if table_type == TableType::Set
        && let Some(node) = link.as_ref()
    {
        if node.prefix.pseudo_deleted() {
            add_nitems(&counters, locks, hvalue, 1);
        } else if new_only {
            free_term(&counters, object);
            return (false, None, 0);
        }
        counters.replace(link, object);
        return (true, None, 0);
    }
    if new_only {
        // key_clash_fail: only pseudo-deleted nodes of the key may be present; the new object
        // never revives one of them.
        let mut node = link.as_deref();
        while let Some(current) = node.filter(|node| has_key(node)) {
            if !current.prefix.pseudo_deleted() {
                free_term(&counters, object);
                return (false, None, 0);
            }
            node = current.prefix.next.as_deref();
        }
    } else if table_type == TableType::Bag {
        let mut cursor = &mut *link;
        let mut at_group_head = true;
        let mut revived = None;
        while let Some(node) = cursor.as_deref_mut().filter(|node| has_key(node)) {
            if node.exact_eq_stored(&object, keypos, HASH_DBTERM_OFFSET) {
                if !node.prefix.pseudo_deleted() {
                    free_term(&counters, object);
                    return (true, None, extra_reds);
                }
                add_nitems(&counters, locks, hvalue, 1);
                // Readers that passed the head of the run may not see this object alone.
                open();
                node.prefix.set_pseudo_deleted(false);
                if at_group_head {
                    close();
                    free_term(&counters, object);
                    return (true, None, extra_reds);
                }
                // Move to the head of the key's run to preserve key insertion order.
                let mut node = take_chain(cursor).unwrap();
                relink(cursor, take_chain(&mut node.prefix.next));
                revived = Some(node);
                break;
            }
            cursor = &mut cursor.as_mut().unwrap().prefix.next;
            at_group_head = false;
            extra_reds += 1;
        }
        if let Some(mut node) = revived {
            relink(&mut node.prefix.next, take_chain(link));
            relink(link, Some(node));
            close();
            free_term(&counters, object);
            return (true, None, extra_reds);
        }
    }
    HashWriter::link_in(link, object);
    add_nitems(&counters, locks, hvalue, 1);
    (
        true,
        Some(nitems_estimate(&counters, locks, hvalue)),
        extra_reds,
    )
}

/// Insert a source term at the point where erts receives the caller's heap object.
// Port of erts/emulator/beam/erl_db_hash.c (db_put_hash), OTP-29.1.1.
#[allow(clippy::too_many_arguments)]
#[inline(always)]
fn put_term_in_bucket(
    bucket: &mut HashBucket,
    term: Term,
    key: Term,
    hvalue: u64,
    key_clash_fail: bool,
    common: &DbTableCommon,
    (locks, sections): (&HashLocks, &Sections),
    consumed_reds_p: &mut isize,
) -> Result<(bool, Option<isize>), EtsError> {
    let keypos = common.keypos as usize;
    let has_key =
        |node: &HashNode| node.prefix.hvalue() == hvalue && exact_key(node.key(keypos), key);
    let mut link = &mut bucket.head;
    while link.as_ref().is_some_and(|node| !has_key(node)) {
        link = &mut link.as_mut().unwrap().prefix.next;
    }

    if let Some(node) = link.as_mut()
        && common.status.get() & DB_SET != 0
    {
        let revived = node.prefix.pseudo_deleted();
        if revived {
            add_nitems(&common.counters, locks, hvalue, 1);
        } else if key_clash_fail {
            return Ok((false, None));
        }
        if common.lookups_run_beside() {
            HashWriter::new(common).overwrite(link, term, hvalue, keypos);
            return Ok((true, None));
        }
        if revived {
            node.prefix.set_pseudo_deleted(false);
        }
        // replace_dbterm: the stored term is rewritten in the existing block.
        StoredTerm::replace_from_input(&common.counters, node, term, common.compress, keypos);
        return Ok((true, None));
    }

    let counters = HashWriter::new(common);
    let open = || {
        if counters.concurrent() {
            sections.open();
        }
    };
    let close = || {
        if counters.concurrent() {
            sections.close();
        }
    };
    if key_clash_fail {
        // key_clash_fail accepts only a key run containing pseudo-deleted rows.
        let mut node = link.as_deref();
        while let Some(current) = node.filter(|node| has_key(node)) {
            if !current.prefix.pseudo_deleted() {
                return Ok((false, None));
            }
            node = current.prefix.next.as_deref();
        }
    } else if common.status.get() & DB_BAG != 0 {
        let mut cursor = &mut *link;
        let mut at_group_head = true;
        let mut revived = None;
        while let Some(node) = cursor.as_deref_mut().filter(|node| has_key(node)) {
            if node.exact_eq_input(term, keypos, HASH_DBTERM_OFFSET) {
                if !node.prefix.pseudo_deleted() {
                    return Ok((true, None));
                }
                add_nitems(&counters, locks, hvalue, 1);
                // Readers that passed the head of the run may not see this object alone.
                open();
                node.prefix.set_pseudo_deleted(false);
                if at_group_head {
                    close();
                    return Ok((true, None));
                }
                let mut node = take_chain(cursor).unwrap();
                relink(cursor, take_chain(&mut node.prefix.next));
                revived = Some(node);
                break;
            }
            cursor = &mut cursor.as_mut().unwrap().prefix.next;
            at_group_head = false;
            *consumed_reds_p += 1;
        }
        if let Some(mut node) = revived {
            relink(&mut node.prefix.next, take_chain(link));
            relink(link, Some(node));
            close();
            return Ok((true, None));
        }
    }

    let mut object = StoredTerm::copy_for_table::<crate::db::HashPrefix>(
        Some(&counters),
        term,
        common.compress,
        keypos,
    );
    object.prefix.set_hvalue(hvalue);
    HashWriter::link_in(link, object);
    add_nitems(&counters, locks, hvalue, 1);
    Ok((true, Some(nitems_estimate(&counters, locks, hvalue))))
}

/// Run `change`, which removes the objects of one key, as one step for lookups in a bag.
#[inline(always)]
fn bag_section<R>(sections: &Sections, counters: HashWriter<'_>, change: impl FnOnce() -> R) -> R {
    let section = counters.concurrent_bag();
    if section {
        sections.open();
    }
    let result = change();
    if section {
        sections.close();
    }
    result
}

/// The bucket walk of `db_erase_hash`; returns the number of items removed from the count.
// Port of erts/emulator/beam/erl_db_hash.c (db_erase_hash), OTP-29.1.1.
fn erase_in_bucket(
    counters: HashWriter<'_>,
    bucket: &mut HashBucket,
    hvalue: u64,
    keypos: usize,
    key: Term,
    mut add_fixed_deletion: impl FnMut() -> bool,
) -> (isize, Option<HashDbTerm>) {
    let mut link = &mut bucket.head;
    let mut count = 0;
    let mut free_us = None;
    while let Some(node) = link.as_ref() {
        let pseudo_deleted = node.prefix.pseudo_deleted();
        let same_live_key =
            !pseudo_deleted && node.prefix.hvalue() == hvalue && exact_key(node.key(keypos), key);
        if same_live_key {
            count += 1;
            if count == 1 && add_fixed_deletion() {
                // Pseudo remove (no need to keep several of the same key).
                let node = link.as_mut().unwrap();
                node.prefix.set_pseudo_deleted(true);
                link = &mut node.prefix.next;
            } else {
                counters.unlink(link, &mut free_us);
            }
            continue;
        }
        if count != 0 && !pseudo_deleted {
            break;
        }
        link = &mut link.as_mut().unwrap().prefix.next;
    }
    (count, free_us)
}

// Port of erts/emulator/beam/erl_db_hash.c (free_term) and erl_db.c (erts_db_free).
fn free_term(counters: &FlxCtr, term: HashDbTerm) {
    db_free_term(counters, term);
}

/// Release the unlinked terms after the bucket lock is released.
// Port of erts/emulator/beam/erl_db_hash.c (free_term_list), OTP-29.1.1.
fn free_term_list(counters: HashWriter<'_>, mut free_us: Option<HashDbTerm>) {
    while let Some(mut node) = free_us {
        free_us = node.prefix.next.take();
        free_term(&counters, node);
    }
}

/// The bucket walk of `db_erase_object_hash`.
// Port of erts/emulator/beam/erl_db_hash.c (db_erase_object_hash), OTP-29.1.1.
#[allow(clippy::too_many_arguments)]
fn erase_object_in_bucket(
    counters: HashWriter<'_>,
    bucket: &mut HashBucket,
    hvalue: u64,
    keypos: usize,
    key: Term,
    object: Term,
    table_type: TableType,
    mut add_fixed_deletion: impl FnMut() -> bool,
) -> (isize, Option<HashDbTerm>) {
    let mut link = &mut bucket.head;
    let (mut count, mut nkeys) = (0, 0);
    let mut free_us = None;
    while let Some(node) = link.as_mut() {
        let same_key = node.prefix.hvalue() == hvalue && exact_key(node.key(keypos), key);
        if same_key && !node.prefix.pseudo_deleted() {
            nkeys += 1;
            if node.exact_eq_input(object, keypos, HASH_DBTERM_OFFSET) {
                count += 1;
                if nkeys == 1 && add_fixed_deletion() {
                    node.prefix.set_pseudo_deleted(true);
                    link = &mut link.as_mut().unwrap().prefix.next;
                } else {
                    counters.unlink(link, &mut free_us);
                }
                if table_type == TableType::DuplicateBag {
                    continue;
                }
                break;
            }
        } else if count != 0 && !node.prefix.pseudo_deleted() {
            break;
        }
        link = &mut link.as_mut().unwrap().prefix.next;
    }
    (count, free_us)
}

/// The bucket walk of `db_take_hash`: the objects of the first live key and the number of
/// nodes removed from the count.
// Port of erts/emulator/beam/erl_db_hash.c (db_take_hash), OTP-29.1.1.
#[allow(clippy::too_many_arguments)]
fn take_in_bucket<H: arinsal_term::HeapWithOffHeap>(
    counters: HashWriter<'_>,
    bucket: &mut HashBucket,
    hvalue: u64,
    keypos: usize,
    key: Term,
    table_type: TableType,
    dst: &mut H,
    mut add_fixed_deletion: impl FnMut() -> bool,
) -> Result<(Vec<Term>, isize, Option<HashDbTerm>), EtsError> {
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
    let mut free_us = None;
    while let Some(node) = link.as_mut() {
        if !node.prefix.pseudo_deleted() {
            match node.copy_out(keypos, HASH_DBTERM_OFFSET, dst) {
                Ok(value) => values.push(value),
                Err(error) => {
                    free_term_list(counters, free_us);
                    return Err(error);
                }
            }
        }
        count += 1;
        // Pseudo remove only the first node (no need to keep several of the same key).
        if count == 1 && add_fixed_deletion() {
            node.prefix.set_pseudo_deleted(true);
            link = &mut link.as_mut().unwrap().prefix.next;
        } else {
            counters.unlink(link, &mut free_us);
        }
        if !multi || !link.as_ref().is_some_and(|next| has_key(next)) {
            break;
        }
    }
    if multi {
        values.reverse();
    }
    Ok((values, count, free_us))
}

#[inline]
fn exact_key(left: Term, right: Term) -> bool {
    arinsal_term::exact_eq(left, right)
}

// The `db_hash` entries of `tb->common.meth`. `TableGuard::Write` is `tb->common.is_thread_safe`:
// the bucket locks of `WLOCK_HASH`/`RLOCK_HASH` are only taken under a shared table lock.
use crate::db::{
    DB_BAG, DB_SET, DbTableCommon, TableGuard, TableReadGuard, db_key_and_objects, key_of,
};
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

// Port of erts/emulator/beam/erl_db_hash.c (db_put_hash), OTP-29.1.1.
pub(super) fn db_put_hash(
    tb: &mut TableGuard<'_>,
    obj: Term,
    key_clash_fail: bool,
    consumed_reds_p: &mut isize,
) -> Result<bool, EtsError> {
    let common = tb.common();
    let key = crate::db::dbterm::getkey(obj, common.keypos as usize);
    let hash = ets_hash(key);
    match tb {
        TableGuard::Read(tb) => tb.hash().insert_term_shared(
            common,
            obj,
            key,
            hash,
            key_clash_fail,
            tb.hash_resize_state(),
            consumed_reds_p,
        ),
        TableGuard::Write(tb) => tb.hash_mut().insert_term_exclusive(
            common,
            obj,
            key,
            hash,
            key_clash_fail,
            consumed_reds_p,
        ),
    }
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

// Port of erts/emulator/beam/erl_db_hash.c (db_erase_hash), OTP-29.1.1.
pub(super) fn db_erase_hash(tb: &mut TableGuard<'_>, key: Term) {
    let counters = HashWriter::new(tb.common());
    let keypos = tb.keypos();
    match tb {
        TableGuard::Read(tb) => tb.hash().delete_key_shared(
            counters,
            key,
            ets_hash(key),
            keypos,
            &tb.common().fix_count,
            tb.hash_resize_state(),
        ),
        TableGuard::Write(tb) => {
            let fixed = tb.is_fixed();
            tb.hash_mut()
                .delete_key_exclusive(counters, key, ets_hash(key), keypos, fixed);
        }
    }
}

// Port of erts/emulator/beam/erl_db_hash.c (db_erase_object_hash), OTP-29.1.1.
pub(super) fn db_erase_object_hash(tb: &mut TableGuard<'_>, object: Term) -> Result<(), EtsError> {
    let counters = HashWriter::new(tb.common());
    let keypos = tb.keypos();
    let key = key_of(object, keypos)?;
    let table_type = tb.table_type();
    match tb {
        TableGuard::Read(tb) => tb.hash().delete_object_shared(
            counters,
            key,
            ets_hash(key),
            keypos,
            object,
            table_type,
            (&tb.common().fix_count, tb.hash_resize_state()),
        ),
        TableGuard::Write(tb) => {
            let fixed = tb.is_fixed();
            tb.hash_mut().delete_object_exclusive(
                counters,
                key,
                ets_hash(key),
                keypos,
                object,
                table_type,
                fixed,
            );
        }
    }
    Ok(())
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

// Port of erts/emulator/beam/erl_db_hash.c (db_take_hash), OTP-29.1.1.
pub(super) fn db_take_hash(
    tb: &mut TableGuard<'_>,
    key: Term,
    ret: &mut ProcessHeapHandle<'_>,
) -> Result<Term, EtsError> {
    let counters = HashWriter::new(tb.common());
    let keypos = tb.keypos();
    let table_type = tb.table_type();
    let objects = match tb {
        TableGuard::Read(tb) => tb.hash().take_shared(
            counters,
            key,
            ets_hash(key),
            keypos,
            table_type,
            (&tb.common().fix_count, tb.hash_resize_state()),
            ret,
        ),
        TableGuard::Write(tb) => {
            let fixed = tb.is_fixed();
            tb.hash_mut().take_exclusive(
                counters,
                key,
                ets_hash(key),
                keypos,
                table_type,
                fixed,
                ret,
            )
        }
    }?;
    Ok(TermBuilder::new(ret).list_from_slice(&objects))
}

// Port of erts/emulator/beam/erl_db_hash.c
// (db_delete_all_objects_get_nitems_from_holder_hash), OTP-29.1.1.
pub(super) fn db_delete_all_objects_get_nitems_from_holder_hash(
    nitems_holder: Term,
    _ret: &mut ProcessHeapHandle<'_>,
) -> Result<Term, EtsError> {
    Ok(nitems_holder)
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

// Port of erts/emulator/beam/erl_db_hash.c (db_put_dbterm_hash), OTP-29.1.1.
pub(super) fn db_put_dbterm_hash(
    tb: &mut crate::db::TableWriteGuard<'_>,
    obj: crate::db::PreparedObject,
) -> usize {
    let counters = HashWriter::new(tb.common());
    let keypos = tb.keypos();
    let fixed = tb.is_fixed();
    let table_type = tb.table_type();
    let (accepted, consumed_reds) = tb.hash_mut().insert_exclusive_counted(
        counters,
        obj.stored.hash_object(),
        obj.hash,
        table_type,
        keypos,
        fixed,
        false,
    );
    debug_assert!(accepted);
    consumed_reds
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

// Port of erts/emulator/beam/erl_db_hash.c (db_free_empty_table_hash), OTP-29.1.1.
pub(super) fn db_free_empty_table_hash(tb: &mut crate::db::TableWriteGuard<'_>) {
    debug_assert_eq!(tb.hash().count_items_exclusive(&tb.common().counters), 0);
    loop {
        let mut reds = isize::MAX;
        db_free_table_continue_hash(tb, &mut reds);
        if reds >= 0 {
            break;
        }
    }
}

// Port of erts/emulator/beam/erl_db_hash.c (db_free_table_continue_hash), OTP-29.1.1.
pub(super) fn db_free_table_continue_hash(
    tb: &mut crate::db::TableWriteGuard<'_>,
    reds: &mut isize,
) {
    let counters = HashWriter::new(tb.common());
    tb.hash_mut().free_table_continue(counters, reds);
    if *reds >= 0 {
        crate::db::debug_assert_table_memory(tb, &[0]);
    }
}

// Port of erts/emulator/beam/erl_db_hash.c (db_delete_all_objects_hash), OTP-29.1.1.
pub(super) fn db_delete_all_objects_hash(
    tb: &mut crate::db::TableWriteGuard<'_>,
    reds: &mut isize,
    nitems_holder_wb: Option<(&mut ProcessHeapHandle<'_>, &mut Term)>,
) {
    let counters = HashWriter::new(tb.common());
    if let Some((p, holder)) = nitems_holder_wb {
        let nitems = tb.hash().count_items_exclusive(&counters);
        *holder = TermBuilder::new(p).int_from_i128(nitems as i128);
    }
    let fixed = tb.is_fixed();
    let r#type = tb.common().r#type;
    let resize_state = tb.hash_resize_state();
    tb.hash_mut()
        .delete_all_objects_continue(counters, reds, fixed, r#type, resize_state);
}

#[cfg(test)]
mod concurrent_tests {
    use super::*;
    use similar_asserts::assert_eq;

    #[test]
    fn adaptive_hash_locks_keep_bucket_addresses_and_item_counters() {
        // The fine locks are frequent-read rwlocks, sized by the late-init topology as in erts.
        crate::nif_test_support::start_nif_test_scheduler();
        let counters = FlxCtr::new(true);
        let mut storage = HashStorage::new();
        storage.db_create_hash(
            &counters,
            crate::db::DB_SET | DB_FINE_LOCKED | DB_FINE_LOCKED_AUTO | DB_FREQ_READ,
            0,
        );
        let bucket = std::ptr::from_mut(storage.segtab.bucket_exclusive(11));
        storage.add_items(&counters, 11, 3);
        let request = AtomicUsize::new(RESIZE_NORMAL);

        request.store(RESIZE_GROW, Ordering::Relaxed);
        assert!(
            storage
                .adapt_number_of_locks(&counters, &request, true, true)
                .is_none()
        );
        assert_eq!(storage.lock_count(), 64);
        assert_eq!(request.load(Ordering::Relaxed), RESIZE_NORMAL);

        request.store(RESIZE_GROW, Ordering::Relaxed);
        assert!(
            storage
                .adapt_number_of_locks(&counters, &request, false, true)
                .is_some()
        );
        assert_eq!(storage.lock_count(), 128);
        assert_eq!(
            std::ptr::from_mut(storage.segtab.bucket_exclusive(11)),
            bucket
        );
        assert_eq!(storage.estimated_items(&counters, 11), 192);

        request.store(RESIZE_SHRINK, Ordering::Relaxed);
        assert!(
            storage
                .adapt_number_of_locks(&counters, &request, false, true)
                .is_some()
        );
        assert_eq!(storage.lock_count(), 64);
        assert_eq!(
            std::ptr::from_mut(storage.segtab.bucket_exclusive(11)),
            bucket
        );
        assert_eq!(storage.estimated_items(&counters, 11), 192);
    }

    #[test]
    fn unfix_restores_and_restarts_a_fixdel_tail() {
        crate::nif_test_support::start_nif_test_scheduler();
        let counters = FlxCtr::new(false);
        let mut storage = HashStorage::new();
        storage.db_create_hash(&counters, crate::db::DB_SET, 0);
        let mem_before = counters.read_approx(crate::db::MEM_COUNTER_ID);
        let table_memory = || counters.read_approx(crate::db::MEM_COUNTER_ID) - mem_before;
        let misc_before = crate::db::erts_get_ets_misc_mem_size();
        // The test thread is no scheduler, so it allocates on instance 0; the scheduler
        // instances are owned by their live threads and cannot be read from here.
        let short_lived_bytes = || {
            let info = arinsal_alloc::typed::allocator_info("sl_alloc", 0, false).unwrap();
            info.mbcs.blocks_size() + info.sbcs.blocks_size()
        };
        let short_lived_before = short_lived_bytes();
        assert!(!add_fixed_deletion(&storage.fixdel, &counters, 0, || 1, 1,));
        similar_asserts::assert_eq!(table_memory(), 0);
        similar_asserts::assert_eq!(crate::db::erts_get_ets_misc_mem_size(), misc_before);
        similar_asserts::assert_eq!(short_lived_bytes(), short_lived_before);

        assert!(add_fixed_deletion(&storage.fixdel, &counters, 0, || 1, 0,));
        storage.unfix(HashWriter::exclusive(&counters), || true);
        similar_asserts::assert_eq!(table_memory(), 16);
        similar_asserts::assert_eq!(crate::db::erts_get_ets_misc_mem_size() - misc_before, 16);
        assert!(short_lived_bytes() >= short_lived_before + 16);

        let mut checks = 0;
        storage.unfix(HashWriter::exclusive(&counters), || {
            checks += 1;
            checks == 1
        });
        similar_asserts::assert_eq!(table_memory(), 0);
        similar_asserts::assert_eq!(crate::db::erts_get_ets_misc_mem_size(), misc_before);
        similar_asserts::assert_eq!(short_lived_bytes(), short_lived_before);
        assert!(storage.fixdel.head_mut().is_none());
    }
}
