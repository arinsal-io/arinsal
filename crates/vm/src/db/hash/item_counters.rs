//! The item counters of a hash table: the shared counter and the per-lock-stripe counters.
//! Port of erts/emulator/beam/erl_db_hash.c (ADD_NITEMS, NITEMS_ESTIMATE), OTP-29.1.1.

use super::HashStorage;
use crate::db::NITEMS_COUNTER_ID;
use crate::db::flxctr::FlxCtr;
use crate::db::raw::hash_table::{HashLocks, NLOCKS_WITH_ITEM_COUNTERS};
use std::sync::atomic::Ordering;

// Port of erts/emulator/beam/erl_db_hash.c (ADD_NITEMS), OTP-29.1.1.
#[inline(always)]
pub(super) fn add_nitems(counters: &FlxCtr, locks: &HashLocks, hash: u64, delta: isize) {
    if counters.is_decentralized() {
        locks
            .nitems(hash as usize)
            .expect("decentralized hash counters")
            .fetch_add(delta, Ordering::Relaxed);
    }
    counters.add(NITEMS_COUNTER_ID, delta);
}

// Port of erts/emulator/beam/erl_db_hash.c (NITEMS_ESTIMATE), OTP-29.1.1.
#[inline]
pub(super) fn nitems_estimate(counters: &FlxCtr, locks: &HashLocks, hash: u64) -> isize {
    if counters.is_decentralized() {
        locks
            .nitems(hash as usize)
            .expect("decentralized hash counters")
            .load(Ordering::Relaxed)
            * NLOCKS_WITH_ITEM_COUNTERS as isize
    } else {
        counters.read_centralized(NITEMS_COUNTER_ID)
    }
}

impl HashStorage {
    // Port of erts/emulator/beam/erl_db_hash.c (get_nitems_from_locks_or_counter), OTP-29.1.1.
    pub(super) fn count_items_exclusive(&self, counters: &FlxCtr) -> usize {
        let count = if self.is_decentralized_ctrs(counters) {
            self.locks.count_items()
        } else {
            counters.read_centralized(NITEMS_COUNTER_ID)
        };
        count as usize
    }

    /// `IS_DECENTRALIZED_CTRS`.
    #[inline]
    pub(super) fn is_decentralized_ctrs(&self, counters: &FlxCtr) -> bool {
        counters.is_decentralized()
    }

    /// `RESET_NITEMS`.
    pub(super) fn reset_nitems(&self, counters: &FlxCtr) {
        counters.reset(NITEMS_COUNTER_ID);
    }

    /// `ADD_NITEMS`.
    // Port of erts/emulator/beam/erl_db_hash.c (ADD_NITEMS), OTP-29.1.1.
    #[inline(always)]
    pub(super) fn add_items(&self, counters: &FlxCtr, hval: u64, delta: isize) {
        add_nitems(counters, &self.locks, hval, delta);
    }

    /// `NITEMS_ESTIMATE`.
    // Port of erts/emulator/beam/erl_db_hash.c (NITEMS_ESTIMATE), OTP-29.1.1.
    #[inline]
    pub(super) fn estimated_items(&self, counters: &FlxCtr, hval: u64) -> isize {
        nitems_estimate(counters, &self.locks, hval)
    }
}
