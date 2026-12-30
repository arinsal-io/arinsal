//! Iteration over a table: first, next, slot and their raw and lookup variants.
//! Port of erts/emulator/beam/erl_db_hash.c (db_first_hash_common, db_next_hash_common, db_slot_hash, raw_find_next, db_raw_next_hash), OTP-29.1.1.

use super::lookup::exact_key;
use super::{HashIter, HashNode, HashStorage, RawHashIter, ets_hash};
use crate::db::dbterm::{bucket_term_list, get_term_list};
use crate::db::raw::hash_table::HashReadLock;
use crate::db::{DB_BAG, DB_DUPLICATE_BAG, DbTableCommon, EtsError, LockedHeap, TableReadGuard};
use arinsal_term::{ProcessHeapHandle, Term, TermBuilder, atoms, copy_term};

// Port of erts/emulator/beam/erl_db_hash.c (db_copy_key_hash), OTP-29.1.1.
fn db_copy_key_hash(tb: &DbTableCommon, b: &HashNode, ret: &mut ProcessHeapHandle<'_>) -> Term {
    copy_term(b.key(tb.keypos as usize), ret)
}

/// `{Key, Objects}` of the key whose first live object is `b`.
// Port of erts/emulator/beam/erl_db_hash.c (db_copy_key_and_objects_hash), OTP-29.1.1.
fn db_copy_key_and_objects_hash(
    tb: &DbTableCommon,
    b: &HashNode,
    ret: &mut ProcessHeapHandle<'_>,
) -> Result<Term, EtsError> {
    let key = db_copy_key_hash(tb, b, ret);
    let heap = LockedHeap::new(ProcessHeapHandle(&mut *ret.0), None);
    let keypos = tb.keypos as usize;
    let objects = get_term_list(b, tb.r#type, keypos, key, b.prefix.hvalue(), heap);
    if objects.is_non_value() {
        return Err(EtsError::BadArg);
    }
    Ok(TermBuilder::new(ret).tuple2(key, objects))
}

/// What `func` makes of the first live object, `None` for an empty table.
// Port of erts/emulator/beam/erl_db_hash.c (db_first_hash_common), OTP-29.1.1.
fn db_first_hash_common<R>(
    tb: &TableReadGuard<'_>,
    func: impl FnOnce(&HashNode) -> R,
) -> Option<R> {
    let storage = tb.hash();
    storage.with_next_live(0, storage.locks.read(0), func)
}

// Port of erts/emulator/beam/erl_db_hash.c (db_first_hash), OTP-29.1.1.
pub(in crate::db) fn db_first_hash(
    tb: &TableReadGuard<'_>,
    ret: &mut ProcessHeapHandle<'_>,
) -> Result<Option<Term>, EtsError> {
    Ok(db_first_hash_common(tb, |b| {
        db_copy_key_hash(tb.common(), b, ret)
    }))
}

// Port of erts/emulator/beam/erl_db_hash.c (db_first_lookup_hash), OTP-29.1.1.
pub(in crate::db) fn db_first_lookup_hash(
    tb: &TableReadGuard<'_>,
    ret: &mut ProcessHeapHandle<'_>,
) -> Result<Term, EtsError> {
    db_first_hash_common(tb, |b| db_copy_key_and_objects_hash(tb.common(), b, ret))
        .unwrap_or(Ok(Term::atom(atoms::EOT)))
}

/// What `func` makes of the first live object behind those of `key`, `None` at the end of the
/// table.
// Port of erts/emulator/beam/erl_db_hash.c (db_next_hash_common), OTP-29.1.1.
fn db_next_hash_common<R>(
    tb: &TableReadGuard<'_>,
    key: Term,
    func: impl FnOnce(&HashNode) -> R,
) -> Result<Option<R>, EtsError> {
    let storage = tb.hash();
    let keypos = tb.keypos();
    let hval = ets_hash(key);
    let has_key = |b: &HashNode| b.prefix.hvalue() == hval && exact_key(b.key(keypos), key);
    let mut lock = storage.locks.read(hval as usize);
    let ix = storage.slot_index(hval);
    let mut bucket = RawHashIter {
        next: storage.segtab.bucket(ix, &lock).head.as_deref(),
    };
    if !bucket.any(has_key) {
        return Err(EtsError::BadArg);
    }
    let mut live = HashIter { next: bucket.next };
    // All objects of a key are in one bucket.
    let next = if tb.common().r#type & (DB_BAG | DB_DUPLICATE_BAG) != 0 {
        live.find(|b| !has_key(b))
    } else {
        live.next()
    };
    if let Some(b) = next {
        return Ok(Some(func(b)));
    }
    Ok(storage
        .next_slot(ix, &mut lock)
        .and_then(|ix| storage.with_next_live(ix, lock, func)))
}

// Port of erts/emulator/beam/erl_db_hash.c (db_next_hash), OTP-29.1.1.
pub(in crate::db) fn db_next_hash(
    tb: &TableReadGuard<'_>,
    key: Term,
    ret: &mut ProcessHeapHandle<'_>,
) -> Result<Option<Term>, EtsError> {
    db_next_hash_common(tb, key, |b| db_copy_key_hash(tb.common(), b, ret))
}

// Port of erts/emulator/beam/erl_db_hash.c (db_next_lookup_hash), OTP-29.1.1.
pub(in crate::db) fn db_next_lookup_hash(
    tb: &TableReadGuard<'_>,
    key: Term,
    ret: &mut ProcessHeapHandle<'_>,
) -> Result<Term, EtsError> {
    db_next_hash_common(tb, key, |b| {
        db_copy_key_and_objects_hash(tb.common(), b, ret)
    })?
    .unwrap_or(Ok(Term::atom(atoms::EOT)))
}

// Port of erts/emulator/beam/erl_db_hash.c (db_slot_hash), OTP-29.1.1.
pub(in crate::db) fn db_slot_hash(
    tb: &TableReadGuard<'_>,
    slot: usize,
    ret: &mut ProcessHeapHandle<'_>,
) -> Result<Option<Term>, EtsError> {
    let storage = tb.hash();
    let lock = storage.locks.read(slot);
    let nactive = storage.nactive();
    if slot >= nactive {
        return if slot == nactive {
            Ok(None)
        } else {
            Err(EtsError::BadArg)
        };
    }
    let bucket = storage.segtab.bucket(slot, &lock);
    let heap = LockedHeap::new(ProcessHeapHandle(&mut *ret.0), None);
    let objects = bucket_term_list(bucket.head.as_deref(), tb.keypos(), heap);
    if objects.is_non_value() {
        return Err(EtsError::BadArg);
    }
    Ok(Some(objects))
}

// Port of erts/emulator/beam/erl_db_hash.c (db_raw_first_hash), OTP-29.1.1.
pub(in crate::db) fn db_raw_first_hash(
    tb: &TableReadGuard<'_>,
    ret: &mut ProcessHeapHandle<'_>,
) -> Result<Option<Term>, EtsError> {
    let storage = tb.hash();
    Ok(storage.raw_find_next(0, storage.locks.read(0), |b| {
        db_copy_key_hash(tb.common(), b, ret)
    }))
}

// Port of erts/emulator/beam/erl_db_hash.c (db_raw_next_hash), OTP-29.1.1.
pub(in crate::db) fn db_raw_next_hash(
    tb: &TableReadGuard<'_>,
    key: Term,
    ret: &mut ProcessHeapHandle<'_>,
) -> Result<Option<Term>, EtsError> {
    let storage = tb.hash();
    let keypos = tb.keypos();
    let hval = ets_hash(key);
    let has_key = |b: &HashNode| b.prefix.hvalue() == hval && exact_key(b.key(keypos), key);
    let mut lock = storage.locks.read(hval as usize);
    let ix = storage.slot_index(hval);
    let mut bucket = RawHashIter {
        next: storage.segtab.bucket(ix, &lock).head.as_deref(),
    };
    if !bucket.any(has_key) {
        return Err(EtsError::BadArg);
    }
    if let Some(b) = bucket.find(|b| !has_key(b)) {
        return Ok(Some(db_copy_key_hash(tb.common(), b, ret)));
    }
    Ok(storage
        .next_slot(ix, &mut lock)
        .and_then(|ix| storage.raw_find_next(ix, lock, |b| db_copy_key_hash(tb.common(), b, ret))))
}

impl HashStorage {
    /// Visit the first live object of the buckets from `ix` on, in the order of `next_slot`,
    /// under the lock of its bucket.
    // Port of erts/emulator/beam/erl_db_hash.c (next_live), OTP-29.1.1.
    #[inline]
    fn with_next_live<'a, R>(
        &'a self,
        mut ix: usize,
        mut lock: HashReadLock<'a>,
        visit: impl FnOnce(&HashNode) -> R,
    ) -> Option<R> {
        loop {
            let mut live = HashIter {
                next: self.segtab.bucket(ix, &lock).head.as_deref(),
            };
            if let Some(b) = live.next() {
                return Some(visit(b));
            }
            ix = self.next_slot(ix, &mut lock)?;
        }
    }

    /// Visit the first object of the buckets from `ix` on, pseudo-deleted or not.
    // Port of erts/emulator/beam/erl_db_hash.c (raw_find_next), OTP-29.1.1.
    fn raw_find_next<'a, R>(
        &'a self,
        mut ix: usize,
        mut lock: HashReadLock<'a>,
        visit: impl FnOnce(&HashNode) -> R,
    ) -> Option<R> {
        loop {
            if let Some(b) = self.segtab.bucket(ix, &lock).head.as_deref() {
                return Some(visit(b));
            }
            ix = self.next_slot(ix, &mut lock)?;
        }
    }
}
