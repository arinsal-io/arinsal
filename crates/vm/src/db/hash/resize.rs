//! Growing, shrinking, splitting and joining of buckets, and the adaptive number of locks.
//! Port of erts/emulator/beam/erl_db_hash.c (grow, shrink, split, join, db_finalize_dbterm_hash), OTP-29.1.1.

use super::delete::free_term_list;
use super::{HashBucket, HashStorage};
use crate::db::HashDbTerm;
use crate::db::dbterm::raw_lockless::{HashWriter, ResizeGuard, relink, take_chain};
use crate::db::flxctr::FlxCtr;
use crate::db::raw::hash_table::{
    EXT_SEGSZ as EXT_SEGMENT, FIRST_SEGSZ as FIRST_SEGMENT, HashLocks, LCK_AUTO_MAX_LOCKS,
    NLOCKS_WITH_ITEM_COUNTERS, RESIZE_GROW, RESIZE_NORMAL, RESIZE_SHRINK,
};
use std::sync::atomic::{AtomicUsize, Ordering};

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

impl HashStorage {
    /// Try to become the one resizing thread.
    // Port of erts/emulator/beam/erl_db_hash.c (begin_resizing), OTP-29.1.1.
    fn begin_resizing(&self) -> Option<ResizeGuard<'_>> {
        self.sections.begin_resizing()
    }

    // Port of erts/emulator/beam/erl_db_hash.c (grow), OTP-29.1.1.
    pub(super) fn grow_after_insert(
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
        let section = counters.section(&self.sections);
        self.nactive.store(old_active + 1, Ordering::Relaxed);
        if source == 0 {
            self.szm.store(new_mask, Ordering::Release);
        }
        drop(resize);

        let (from, to) = self.segtab.bucket_pair_mut(source, destination, &mut lock);
        split_bucket(counters, from, to, destination, new_mask);
        drop(section);
        true
    }

    pub(super) fn shrink_after_delete_shared(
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
            let section = counters.section(&self.sections);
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
            drop(section);
            drop(lock);
            if let Some(removed) = removed {
                removed.dealloc(counters, true);
            }
        }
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

    // Port of erts/emulator/beam/erl_db_hash.c (db_put_hash, grow), OTP-29.1.1.
    pub(super) fn grow_exclusive(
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
            let section = counters.section(&self.sections);
            self.nactive.store(old_active + 1, Ordering::Release);
            if source == 0 {
                self.szm.store(mask, Ordering::Release);
            }
            let (from, to) = self.segtab.bucket_pair_exclusive(source, old_active);
            split_bucket(counters, from, to, old_active, mask);
            drop(section);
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

    pub(super) fn set_nslots(&self, counters: &FlxCtr, nslots: usize) {
        self.nslots.store(nslots, Ordering::Relaxed);
        self.calc_shrink_limit(counters, nslots);
    }

    pub(super) fn shrink_limit(&self) -> usize {
        self.shrink_limit.load(Ordering::Relaxed)
    }

    /// Join the last active bucket with the one it was split from. The table is not fixed and has
    /// more than its first segment.
    // Port of erts/emulator/beam/erl_db_hash.c (shrink: the body of its loop), OTP-29.1.1.
    fn join_last_bucket(&mut self, counters: HashWriter<'_>) {
        let source = self.nactive() - 1;
        let mask = self.szm.load(Ordering::Relaxed) >> 1;
        let destination = source & mask;
        let section = counters.section(&self.sections);
        self.nactive.store(source, Ordering::Release);
        if destination == 0 {
            self.szm.store(mask, Ordering::Relaxed);
        }
        let source_head = take_chain(&mut self.segtab.bucket_exclusive(source).head);
        let nslots = self.nslots.load(Ordering::Relaxed);
        let mut removed = None;
        if nslots - source >= EXT_SEGMENT {
            removed = Some(self.segtab.remove_seg(nslots));
            self.set_nslots(&counters, nslots - EXT_SEGMENT);
        }
        join_bucket(
            counters,
            source_head,
            self.segtab.bucket_exclusive(destination),
        );
        drop(section);
        if let Some(removed) = removed {
            removed.dealloc(counters, false);
        }
    }

    /// [`Self::shrink_after_delete_shared`] under the exclusive table lock.
    // Port of erts/emulator/beam/erl_db_hash.c (try_shrink, shrink), OTP-29.1.1.
    pub(super) fn shrink_after_delete(
        &mut self,
        counters: HashWriter<'_>,
        nitems: isize,
        fixed: bool,
    ) {
        // A count below zero is large here, see `shrink_after_delete_shared`.
        let nitems = nitems as usize;
        if fixed {
            return;
        }
        for _ in 0..5 {
            if nitems >= self.shrink_limit() || self.nactive() <= FIRST_SEGMENT {
                break;
            }
            self.join_last_bucket(counters);
        }
    }

    // Port of erts/emulator/beam/erl_db_hash.c (db_hash_adapt_number_of_locks), OTP-29.1.1.
    pub(in crate::db) fn adapt_number_of_locks(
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
}
