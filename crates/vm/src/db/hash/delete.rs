//! Erasing and taking objects from a bucket: db_erase_hash, db_erase_object_hash, db_take_hash.
//! Port of erts/emulator/beam/erl_db_hash.c (db_erase_hash, db_erase_object_hash, db_take_hash), OTP-29.1.1.

use super::fixed_deletions::add_fixed_deletion;
use super::lookup::exact_key;
use super::{HashBucket, HashNode, HashStorage, ets_hash};
use crate::db::dbterm::db_free_term;
use crate::db::dbterm::raw_lockless::HashWriter;
use crate::db::flxctr::FlxCtr;
use crate::db::{EtsError, HASH_DBTERM_OFFSET, HashDbTerm, TableType};
use crate::db::{TableGuard, key_of};
use arinsal_term::Term;
use arinsal_term::{ProcessHeapHandle, TermBuilder};
use std::sync::atomic::{AtomicUsize, Ordering};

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
pub(super) fn free_term(counters: &FlxCtr, term: HashDbTerm) {
    db_free_term(counters, term);
}

/// Release the unlinked terms after the bucket lock is released.
// Port of erts/emulator/beam/erl_db_hash.c (free_term_list), OTP-29.1.1.
pub(super) fn free_term_list(counters: HashWriter<'_>, mut free_us: Option<HashDbTerm>) {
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

// Port of erts/emulator/beam/erl_db_hash.c (db_erase_hash), OTP-29.1.1.
pub(in crate::db) fn db_erase_hash(tb: &mut TableGuard<'_>, key: Term) {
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
pub(in crate::db) fn db_erase_object_hash(
    tb: &mut TableGuard<'_>,
    object: Term,
) -> Result<(), EtsError> {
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

// Port of erts/emulator/beam/erl_db_hash.c (db_take_hash), OTP-29.1.1.
pub(in crate::db) fn db_take_hash(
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

impl HashStorage {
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
                let (count, free_us) = {
                    let _section = counters.removal_section(&self.sections);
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
                };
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
        let (count, free_us) = {
            let _section = counters.removal_section(&self.sections);
            erase_in_bucket(counters, bucket, hash, keypos, key, || {
                fixed && add_fixed_deletion(fixdel, &counters, slot, || usize::from(fixed), 0)
            })
        };
        if count != 0 {
            self.add_items(&counters, hash, -count);
            let nitems = self.estimated_items(&counters, hash);
            self.shrink_after_delete(counters, nitems, fixed);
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
                let (count, free_us) = {
                    let _section = counters.removal_section(&self.sections);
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
                };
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
        let (count, free_us) = {
            let _section = counters.removal_section(&self.sections);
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
        };
        free_term_list(counters, free_us);
        if count != 0 {
            self.add_items(&counters, hash, -count);
            let nitems = self.estimated_items(&counters, hash);
            self.shrink_after_delete(counters, nitems, fixed);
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
                let (values, count, free_us) = {
                    let _section = counters.removal_section(&self.sections);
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
                }?;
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
        let (values, count, free_us) = {
            let _section = counters.removal_section(&self.sections);
            take_in_bucket(counters, bucket, hash, keypos, key, table_type, dst, || {
                fixed && add_fixed_deletion(fixdel, &counters, slot, || usize::from(fixed), 0)
            })
        }?;
        free_term_list(counters, free_us);
        if count != 0 {
            self.add_items(&counters, hash, -count);
            let nitems = self.estimated_items(&counters, hash);
            self.shrink_after_delete(counters, nitems, fixed);
        }
        Ok(values)
    }
}
