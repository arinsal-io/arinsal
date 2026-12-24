//! Iteration over a table: first, next, slot and their raw and lookup variants.
//! Port of erts/emulator/beam/erl_db_hash.c (db_first_hash, db_next_hash, db_slot_hash, db_raw_first_hash, db_raw_next_hash), OTP-29.1.1.

use super::lookup::exact_key;
use super::{HashStorage, RawHashIter, ets_hash};
use crate::db::{EtsError, HASH_DBTERM_OFFSET};
use crate::db::{TableReadGuard, db_key_and_objects};
use arinsal_term::Term;
use arinsal_term::{ProcessHeapHandle, TermBuilder, copy_term, exact_eq};

// Port of erts/emulator/beam/erl_db_hash.c (db_first_hash), OTP-29.1.1.
pub(in crate::db) fn db_first_hash(
    tb: &TableReadGuard<'_>,
    ret: &mut ProcessHeapHandle<'_>,
) -> Result<Option<Term>, EtsError> {
    let keypos = tb.keypos();
    Ok(tb
        .hash()
        .with_first_from_slot(0, |object| copy_term(object.key(keypos), ret)))
}

// Port of erts/emulator/beam/erl_db_hash.c (db_next_hash), OTP-29.1.1.
pub(in crate::db) fn db_next_hash(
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

// Port of erts/emulator/beam/erl_db_hash.c (db_slot_hash), OTP-29.1.1.
pub(in crate::db) fn db_slot_hash(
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

// Port of erts/emulator/beam/erl_db_hash.c (db_raw_first_hash), OTP-29.1.1.
pub(in crate::db) fn db_raw_first_hash(
    tb: &TableReadGuard<'_>,
    ret: &mut ProcessHeapHandle<'_>,
) -> Result<Option<Term>, EtsError> {
    Ok(tb
        .hash()
        .raw_first(tb.keypos())
        .map(|key| copy_term(key, ret)))
}

// Port of erts/emulator/beam/erl_db_hash.c (db_raw_next_hash), OTP-29.1.1.
pub(in crate::db) fn db_raw_next_hash(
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
pub(in crate::db) fn db_first_lookup_hash(
    tb: &TableReadGuard<'_>,
    ret: &mut ProcessHeapHandle<'_>,
) -> Result<Term, EtsError> {
    let key = db_first_hash(tb, ret)?;
    db_key_and_objects(tb, key, ret)
}

// Port of erts/emulator/beam/erl_db_hash.c (db_next_lookup_hash), OTP-29.1.1.
pub(in crate::db) fn db_next_lookup_hash(
    tb: &TableReadGuard<'_>,
    key: Term,
    ret: &mut ProcessHeapHandle<'_>,
) -> Result<Term, EtsError> {
    let next = db_next_hash(tb, key, ret)?;
    db_key_and_objects(tb, next, ret)
}

impl HashStorage {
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
