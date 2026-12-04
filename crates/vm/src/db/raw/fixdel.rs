//! Intrusive hash-table fixed-deletion records.
//! Port of erts/emulator/beam/erl_db_hash.c, OTP-29.1.1.

use crate::db::flxctr::FlxCtr;
use crate::db::{ETS_MISC_MEM_SIZE, MEM_COUNTER_ID};
use arinsal_alloc::typed::{ErtsAlcType, erts_alloc_enomem, erts_alloc_fnf, erts_free};
use std::ptr::{self, NonNull};
use std::sync::atomic::{AtomicPtr, Ordering};

/// One two-word `FixedDeletion` allocated from a hash table's fixed-deletion list.
#[repr(C)]
struct FixedDeletion {
    slot_flags: usize,
    next: *mut FixedDeletion,
}

const FIXDEL_SIZE_WORDS: isize = (size_of::<FixedDeletion>() / size_of::<usize>()) as isize;

// Port of erts/emulator/beam/erl_db_hash.c (alloc_fixdel) and erl_db.h (erts_db_alloc), OTP-29.1.1.
fn alloc_fixdel(counters: &FlxCtr, state: FixedDeletionState) -> NonNull<FixedDeletion> {
    let bytes = size_of::<FixedDeletion>();
    let record = erts_alloc_fnf(ErtsAlcType::DB_FIX_DEL, bytes)
        .unwrap_or_else(|_| erts_alloc_enomem(ErtsAlcType::DB_FIX_DEL, bytes))
        .cast::<FixedDeletion>();
    counters.add(MEM_COUNTER_ID, FIXDEL_SIZE_WORDS);
    ETS_MISC_MEM_SIZE.fetch_add(bytes, Ordering::Relaxed);
    // SAFETY: this block has the alignment and size of FixedDeletion and has not been published.
    unsafe {
        record.as_ptr().write(FixedDeletion {
            slot_flags: state.encode(),
            next: ptr::null_mut(),
        });
    }
    record
}

// Port of erts/emulator/beam/erl_db_hash.c (free_fixdel) and erl_db.h (erts_db_free), OTP-29.1.1.
fn free_fixdel(counters: &FlxCtr, record: NonNull<FixedDeletion>) {
    counters.add(MEM_COUNTER_ID, -FIXDEL_SIZE_WORDS);
    erts_free(ErtsAlcType::DB_FIX_DEL, record.cast());
    ETS_MISC_MEM_SIZE.fetch_sub(size_of::<FixedDeletion>(), Ordering::Relaxed);
}

/// The `slot`, `all`, and `trap` fields from erts' `FixedDeletion`.
#[derive(Clone, Copy)]
pub(in crate::db) struct FixedDeletionState {
    pub(in crate::db) slot: usize,
    pub(in crate::db) all: bool,
    pub(in crate::db) trap: bool,
}

impl FixedDeletionState {
    const ALL_BIT: usize = 1 << (usize::BITS - 2);
    const TRAP_BIT: usize = 1 << (usize::BITS - 1);
    const SLOT_MASK: usize = Self::ALL_BIT - 1;

    fn encode(self) -> usize {
        debug_assert!(self.slot <= Self::SLOT_MASK);
        self.slot
            | if self.all { Self::ALL_BIT } else { 0 }
            | if self.trap { Self::TRAP_BIT } else { 0 }
    }

    fn decode(bits: usize) -> Self {
        Self {
            slot: bits & Self::SLOT_MASK,
            all: bits & Self::ALL_BIT != 0,
            trap: bits & Self::TRAP_BIT != 0,
        }
    }
}

/// The hash table's lock-free `tb->fixdel` head.
// Port of erts/emulator/beam/erl_db_hash.c (`alloc_fixdel`, `link_fixdel`), OTP-29.1.1.
pub(in crate::db) struct FixedDeletions {
    head: AtomicPtr<FixedDeletion>,
}

/// A detached `tb->fixdel` chain processed by `db_unfix_table_hash`.
pub(in crate::db) struct DetachedFixedDeletions<'a> {
    head: *mut FixedDeletion,
    counters: &'a FlxCtr,
}

impl FixedDeletions {
    /// Create a hash table with no fixed-deletion records.
    pub(in crate::db) const fn new() -> Self {
        Self {
            head: AtomicPtr::new(ptr::null_mut()),
        }
    }

    /// Whether `unfix_table_locked` has any pseudo-deleted buckets to purge.
    pub(in crate::db) fn is_empty(&self) -> bool {
        self.head.load(Ordering::Relaxed).is_null()
    }

    /// Allocate and publish one record unless the BIF's own fixation covers it.
    // Port of erts/emulator/beam/erl_db_hash.c (`add_fixed_deletion`, `link_fixdel`), OTP-29.1.1.
    pub(in crate::db) fn link(
        &self,
        counters: &FlxCtr,
        state: FixedDeletionState,
        fixed_count: impl Fn() -> usize,
        fixated_by_me: usize,
    ) -> bool {
        let record = alloc_fixdel(counters, state);
        let mut head = self.head.load(Ordering::Acquire);
        loop {
            if fixed_count() <= fixated_by_me {
                free_fixdel(counters, record);
                return false;
            }
            // SAFETY: only this call owns `record` until its successful compare-exchange publishes
            // it, so changing its next edge cannot race with a reader.
            unsafe { (*record.as_ptr()).next = head };
            match self.head.compare_exchange(
                head,
                record.as_ptr(),
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return true,
                Err(current) => head = current,
            }
        }
    }

    /// Read the first record while the caller owns the table exclusively.
    pub(in crate::db) fn head_mut(&mut self) -> Option<FixedDeletionState> {
        let record = self.head.load(Ordering::Acquire);
        if record.is_null() {
            return None;
        }
        // SAFETY: exclusive table access prevents a concurrent detach or record update; the list
        // owns every published allocation until it is detached.
        Some(FixedDeletionState::decode(unsafe { (*record).slot_flags }))
    }

    /// Update the first record's resume state while the caller owns the table exclusively.
    pub(in crate::db) fn set_head_state(&mut self, state: FixedDeletionState) {
        let record = self.head.load(Ordering::Acquire);
        assert!(!record.is_null());
        // SAFETY: exclusive table access keeps the head allocation live and excludes other writers.
        unsafe { (*record).slot_flags = state.encode() };
    }

    /// Detach all records for `db_unfix_table_hash`.
    // Port of erts/emulator/beam/erl_db_hash.c (`db_unfix_table_hash`), OTP-29.1.1.
    pub(in crate::db) fn detach<'a>(&self, counters: &'a FlxCtr) -> DetachedFixedDeletions<'a> {
        DetachedFixedDeletions {
            head: self.head.swap(ptr::null_mut(), Ordering::AcqRel),
            counters,
        }
    }

    /// Reattach unprocessed records ahead of records linked since the detach.
    // Port of erts/emulator/beam/erl_db_hash.c (`restore_fixdel`), OTP-29.1.1.
    pub(in crate::db) fn restore(&self, mut detached: DetachedFixedDeletions<'_>) {
        if detached.head.is_null() {
            return;
        }
        // SAFETY: the detached chain is exclusively owned here and each link remains valid.
        let tail = unsafe {
            let mut tail = detached.head;
            while !(*tail).next.is_null() {
                tail = (*tail).next;
            }
            tail
        };
        loop {
            let head = self.head.load(Ordering::Acquire);
            // SAFETY: the detached chain has no other owner until publication succeeds.
            unsafe { (*tail).next = head };
            if self
                .head
                .compare_exchange_weak(head, detached.head, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
            {
                detached.head = ptr::null_mut();
                return;
            }
        }
    }
}

impl Default for FixedDeletions {
    fn default() -> Self {
        Self::new()
    }
}

impl DetachedFixedDeletions<'_> {
    /// Read the current record during unfix traversal.
    pub(in crate::db) fn head(&self) -> Option<FixedDeletionState> {
        let record = NonNull::new(self.head)?;
        // SAFETY: this detached list uniquely owns the current record until it is popped or restored.
        Some(FixedDeletionState::decode(unsafe {
            record.as_ref().slot_flags
        }))
    }

    /// Save a partially processed all-slots record's next slot.
    pub(in crate::db) fn set_head_state(&mut self, state: FixedDeletionState) {
        assert!(!self.head.is_null());
        // SAFETY: this detached list uniquely owns its head allocation.
        unsafe { (*self.head).slot_flags = state.encode() };
    }

    /// Remove and free the processed record.
    pub(in crate::db) fn pop_head(&mut self) -> Option<FixedDeletionState> {
        let record = NonNull::new(self.head)?;
        // SAFETY: this detached list uniquely owns the record and its next edge.
        let entry = unsafe { record.as_ref() };
        let state = FixedDeletionState::decode(entry.slot_flags);
        self.head = entry.next;
        free_fixdel(self.counters, record);
        Some(state)
    }
}
impl Drop for DetachedFixedDeletions<'_> {
    fn drop(&mut self) {
        while self.pop_head().is_some() {}
    }
}
