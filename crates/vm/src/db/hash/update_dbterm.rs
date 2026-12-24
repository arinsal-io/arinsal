//! The update handle of a hash table: db_lookup_dbterm_hash and its finalize.
//! Port of erts/emulator/beam/erl_db_hash.c (db_lookup_dbterm_hash, db_finalize_dbterm_hash), OTP-29.1.1.

use super::delete::free_term_list;
use super::fixed_deletions::add_fixed_deletion;
use super::item_counters::{add_nitems, nitems_estimate};
use super::lookup::exact_key;
use super::{HashBucket, HashStorage, ets_hash};
use crate::ProcessHeap;
use crate::db::dbterm::raw_lockless::HashWriter;
use crate::db::raw::hash_table::{HashBp, HashBpReleased, HashLocks};
use crate::db::{
    DbTable, DbUpdateHandle, DbUpdateTerm, DbUpdateU, EtsError, HashDbTerm, StoredTerm,
    with_update_default,
};
use crate::db::{TableGuard, TableReadGuard};
use arinsal_term::Term;
use std::mem::MaybeUninit;
use std::sync::atomic::Ordering;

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
pub(in crate::db) fn db_lookup_dbterm_hash<'h, 'o>(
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
pub(in crate::db) fn db_finalize_dbterm_hash(ok: bool, handle: &mut DbUpdateHandle<'_>) {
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
