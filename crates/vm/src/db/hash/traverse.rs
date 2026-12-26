//! Match traversal of a hash table and iteration over its slots, stripe by stripe.
//! Port of erts/emulator/beam/erl_db_hash.c (match_traverse, match_traverse_continue, next_slot), OTP-29.1.1.

use super::delete::free_term_list;
use super::fixed_deletions::add_fixed_deletion;
use super::{HashIter, HashModifyAction, HashStorage, HashTableWrite, RawHashIter, WriteSlots};
use crate::db::DbTableCommon;
use crate::db::dbterm::TmpDbTerm;
use crate::db::dbterm::raw_lockless::LazySection;
use crate::db::match_spec::MatchProgram;
use crate::db::raw::hash_table::{HashReadLock, uncompressed_dbterm_tuple};
use crate::db::{Chunk, EtsError, HASH_DBTERM_OFFSET, HashScanEnd, NITEMS_COUNTER_ID, StoredTerm};
use arinsal_term::Term;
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

impl HashTableWrite<'_> {
    /// Run the write callbacks of `match_traverse`, ending only at a bucket boundary.
    // Port of erts/emulator/beam/erl_db_hash.c (match_traverse, next_slot_w,
    // select_delete_on_match_res, select_replace_on_match_res), OTP-29.1.1.
    pub(in crate::db) fn match_traverse_write(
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
    pub(in crate::db) fn shrink_after_select_delete(&mut self, fixed: &AtomicUsize, hash: u64) {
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
                let nitems = table.estimated_items(counters, hash);
                table.shrink_after_delete(*counters, nitems, fixed.load(Ordering::Acquire) != 0)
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
    pub(in crate::db) fn match_traverse_read(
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

        let mut scan = program.scan(c_p.proc_ptr());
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
                    let match_res = scan.db_match_dbterm_uncompressed(obj, pam_flags);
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
}
