//! Putting terms into a bucket: set, bag and duplicate_bag, with and without the stripe lock.
//! Port of erts/emulator/beam/erl_db_hash.c (db_put_hash, db_put_dbterm_hash), OTP-29.1.1.

use super::delete::free_term;
use super::item_counters::{add_nitems, nitems_estimate};
use super::lookup::exact_key;
use super::{HashBucket, HashNode, HashStorage, ets_hash};
use crate::db::db_alloc::erts_db_alc_mem_update;
use crate::db::dbterm::raw_lockless::{HashWriter, Sections, relink, take_chain};
use crate::db::raw::hash_table::HashLocks;
use crate::db::{DB_BAG, DB_SET, DbTableCommon, TableGuard};
use crate::db::{EtsError, HASH_DBTERM_OFFSET, HashDbTerm, StoredTerm, TableType};
use arinsal_term::Term;
use std::sync::atomic::{AtomicUsize, Ordering};

/// Whether an object of the key whose run starts at `run` is live.
fn has_live_object(run: &Option<HashDbTerm>, has_key: impl Fn(&HashNode) -> bool) -> bool {
    let mut node = run.as_deref();
    while let Some(current) = node.filter(|node| has_key(node)) {
        if !current.prefix.pseudo_deleted() {
            return true;
        }
        node = current.prefix.next.as_deref();
    }
    false
}

/// Look for an object that a bag must not hold twice in the run of its key, which starts at `run`.
/// A pseudo-deleted one lives again, at the head of the run to preserve key insertion order.
/// Returns whether the bag holds the object now; each object that differs costs a reduction.
// Port of erts/emulator/beam/erl_db_hash.c (db_put_hash, db_put_dbterm_hash: the DB_BAG branch),
// OTP-29.1.1.
#[inline(always)]
fn find_in_bag(
    run: &mut Option<HashDbTerm>,
    hvalue: u64,
    has_key: impl Fn(&HashNode) -> bool,
    is_object: impl Fn(&HashNode) -> bool,
    counters: HashWriter<'_>,
    (locks, sections): (&HashLocks, &Sections),
    consumed_reds_p: &mut isize,
) -> bool {
    let mut link = &mut *run;
    let mut at_head = true;
    loop {
        match link.as_deref() {
            Some(node) if has_key(node) => {
                if is_object(node) {
                    if !node.prefix.pseudo_deleted() {
                        return true;
                    }
                    break;
                }
            }
            _ => return false,
        }
        link = &mut link.as_mut().unwrap().prefix.next;
        at_head = false;
        *consumed_reds_p += 1;
    }
    add_nitems(&counters, locks, hvalue, 1);
    // Readers that passed the head of the run may not see this object alone.
    let _section = counters.section(sections);
    link.as_mut().unwrap().prefix.set_pseudo_deleted(false);
    if !at_head {
        let mut node = take_chain(link).unwrap();
        relink(link, take_chain(&mut node.prefix.next));
        relink(&mut node.prefix.next, take_chain(run));
        relink(run, Some(node));
    }
    true
}

/// Insert a preallocated row, returning the growth estimate only for `Lnew`.
// Port of erts/emulator/beam/erl_db_hash.c (db_put_dbterm_hash), OTP-29.1.1.
fn put_in_bucket(
    bucket: &mut HashBucket,
    object: HashDbTerm,
    table_type: TableType,
    keypos: usize,
    counters: HashWriter<'_>,
    (locks, sections): (&HashLocks, &Sections),
    consumed_reds_p: &mut isize,
) -> Option<isize> {
    let hvalue = object.prefix.hvalue();
    let key = object.key(keypos);
    let has_key =
        |node: &HashNode| node.prefix.hvalue() == hvalue && exact_key(node.key(keypos), key);
    let mut link = &mut bucket.head;
    while link.as_ref().is_some_and(|node| !has_key(node)) {
        link = &mut link.as_mut().unwrap().prefix.next;
    }
    if table_type == TableType::Set
        && let Some(node) = link.as_ref()
    {
        if node.prefix.pseudo_deleted() {
            add_nitems(&counters, locks, hvalue, 1);
        }
        counters.replace(link, object);
        return None;
    }
    if table_type == TableType::Bag
        && find_in_bag(
            link,
            hvalue,
            has_key,
            |node| node.exact_eq_stored(&object, keypos, HASH_DBTERM_OFFSET),
            counters,
            (locks, sections),
            consumed_reds_p,
        )
    {
        free_term(&counters, object);
        return None;
    }
    HashWriter::link_in(link, object);
    add_nitems(&counters, locks, hvalue, 1);
    Some(nitems_estimate(&counters, locks, hvalue))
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
    if key_clash_fail {
        if has_live_object(link, has_key) {
            return Ok((false, None));
        }
    } else if common.status.get() & DB_BAG != 0
        && find_in_bag(
            link,
            hvalue,
            has_key,
            |node| node.exact_eq_input(term, keypos, HASH_DBTERM_OFFSET),
            counters,
            (locks, sections),
            consumed_reds_p,
        )
    {
        return Ok((true, None));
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

// Port of erts/emulator/beam/erl_db_hash.c (db_put_hash), OTP-29.1.1.
pub(in crate::db) fn db_put_hash(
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

// Port of erts/emulator/beam/erl_db_hash.c (db_put_dbterm_hash), OTP-29.1.1.
pub(in crate::db) fn db_put_dbterm_hash(
    tb: &mut crate::db::TableWriteGuard<'_>,
    obj: crate::db::PreparedObject,
) -> usize {
    let counters = HashWriter::new(tb.common());
    let keypos = tb.keypos();
    let fixed = tb.is_fixed();
    let table_type = tb.table_type();
    let mut consumed_reds = 0;
    tb.hash_mut().insert_object_exclusive(
        counters,
        obj.stored.hash_object(),
        obj.hash,
        table_type,
        keypos,
        fixed,
        &mut consumed_reds,
    );
    consumed_reds as usize
}

impl HashStorage {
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

    /// Insert the stored `object` under the exclusive table lock.
    // Port of erts/emulator/beam/erl_db_hash.c (db_put_dbterm_hash), OTP-29.1.1.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn insert_object_exclusive(
        &mut self,
        counters: HashWriter<'_>,
        mut object: HashDbTerm,
        hash: u64,
        table_type: TableType,
        keypos: usize,
        fixed: bool,
        consumed_reds_p: &mut isize,
    ) {
        erts_db_alc_mem_update(&counters, 0, object.db_size_bytes());
        object.prefix.set_hvalue(hash);
        let slot = self.slot_index(hash);
        let nitems = put_in_bucket(
            self.segtab.bucket_exclusive(slot),
            object,
            table_type,
            keypos,
            counters,
            (&self.locks, &self.sections),
            consumed_reds_p,
        );
        if let Some(nitems) = nitems {
            self.grow_exclusive(counters, nitems, || fixed);
        }
    }
}
