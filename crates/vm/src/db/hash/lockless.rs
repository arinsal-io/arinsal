//! Lookups without the table lock (docs/runtime/ets-lock-free-reads.md); the writer side is dbterm/raw_lockless.rs.
//! Port of erts/emulator/beam/erl_db_hash.c (db_get_hash, db_get_element_hash, db_member_hash), OTP-29.1.1.

use super::{HashNode, HashStorage, ets_hash};
use crate::db::dbterm::raw_lockless::{
    RowCursor, copy_bag_elements, copy_bag_rows, copy_row_element, copy_set_row, held,
};
use crate::db::{DbTable, EtsError};
use arinsal_term::Term;
use arinsal_term::{ProcessHeapHandle, exact_eq};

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
pub(in crate::db) fn db_get_hash_lockless(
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
pub(in crate::db) fn db_get_element_hash_lockless(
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
pub(in crate::db) fn db_member_hash_lockless(tb: &DbTable, key: Term) -> Option<bool> {
    let hash = ets_hash(key);
    let storage = tb.hash_shared();
    let state = storage.sections.begin_read()?;
    match storage.find_lockless(state, tb.keypos(), key, hash)? {
        Found::Absent => Some(false),
        // A held row can be the default of an update that fails.
        Found::Row(row, _) => (!held(row)).then_some(true),
    }
}
