//! Lookups under the stripe lock: db_get_hash, db_get_element_hash, db_member_hash and the object visitors.
//! Port of erts/emulator/beam/erl_db_hash.c (db_get_hash, db_get_element_hash, db_member_hash), OTP-29.1.1.

use super::{HashIter, HashStorage, RawHashIter, ets_hash};
use crate::db::TableReadGuard;
use crate::db::dbterm::get_term_list;
use crate::db::raw::hash_table::HashReadLock;
use crate::db::{EtsError, HASH_DBTERM_OFFSET};
use arinsal_term::Term;
use arinsal_term::{ProcessHeapHandle, TermBuilder, exact_eq};

#[inline]
pub(super) fn exact_key(left: Term, right: Term) -> bool {
    arinsal_term::exact_eq(left, right)
}

// Port of erts/emulator/beam/erl_db_hash.c (db_get_hash), OTP-29.1.1.
pub(in crate::db) fn db_get_hash(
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
pub(in crate::db) fn db_get_element_hash(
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
pub(in crate::db) fn db_member_hash(tb: &TableReadGuard<'_>, key: Term) -> bool {
    let keypos = tb.keypos();
    let hash = ets_hash(key);
    tb.hash().with_objects_hash(hash, |objects| {
        objects
            .into_iter()
            .any(|object| object.prefix.hvalue() == hash && exact_eq(object.key(keypos), key))
    })
}

// Port of erts/emulator/beam/erl_db_hash.c (db_get_binary_info_hash), OTP-29.1.1.
pub(in crate::db) fn db_get_binary_info_hash(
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

impl HashStorage {
    pub(super) fn with_objects_hash<R>(
        &self,
        hval: u64,
        visit: impl FnOnce(HashIter<'_>) -> R,
    ) -> R {
        let lock = self.locks.read(hval as usize);
        self.with_objects_locked(hval, &lock, visit)
    }

    // Port of erts/emulator/beam/erl_db_hash.c (analyze_pattern, RLOCK_HASH), OTP-29.1.1.
    pub(in crate::db) fn prefound_slot(&self, keypos: usize, key: Term) -> Option<usize> {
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
}
