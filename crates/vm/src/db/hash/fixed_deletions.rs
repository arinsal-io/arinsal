//! Rows of a fixed table that are deleted later: the pseudo-deleted rows and the unfix that frees them.
//! Port of erts/emulator/beam/erl_db_hash.c (add_fixed_deletion, db_unfix_table_hash), OTP-29.1.1.

use super::delete::free_term_list;
use super::{HashStorage, HashTableWrite};
use crate::db::dbterm::raw_lockless::HashWriter;
use crate::db::flxctr::FlxCtr;
use crate::db::raw::{FixedDeletionState, FixedDeletions};
use std::sync::atomic::Ordering;

// Port of erts/emulator/beam/erl_db_hash.c (add_fixed_deletion, alloc_fixdel, link_fixdel), OTP-29.1.1.
pub(super) fn add_fixed_deletion(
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

impl HashTableWrite<'_> {
    /// Remove pseudo-deleted objects while keeping the appropriate write lock for each bucket.
    // Port of erts/emulator/beam/erl_db_hash.c (db_unfix_table_hash), OTP-29.1.1.
    pub(in crate::db) fn unfix(&mut self, mut is_fixed: impl FnMut() -> bool) -> isize {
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

impl HashStorage {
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
    pub(in crate::db) fn unfix(
        &mut self,
        counters: HashWriter<'_>,
        is_fixed: impl FnMut() -> bool,
    ) -> isize {
        HashTableWrite::Exclusive(self, counters).unfix(is_fixed)
    }

    /// Whether the hash table has a pending fixed-deletion chain.
    pub(in crate::db) fn has_fixed_deletions(&self) -> bool {
        !self.fixdel.is_empty()
    }
}
