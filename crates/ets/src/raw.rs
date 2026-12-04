//! Raw ETS table-pointer access, kept at the boundary where erts stores `DbTable *` values.

use crate::{
    Db, EtsAllCursor, EtsError, OwnedTable, SchedulerTables, SharedTable, StoredTerm, TableLock,
    TableOptions, Tid,
};
use arinsal_term::Term;
use arinsal_thr_progress::ErtsThrPrgrLaterOp;
use std::sync::Arc;
use std::sync::atomic::{AtomicPtr, AtomicUsize, Ordering};

mod counter;
mod fixation;
mod fixdel;
pub(crate) mod hash_table;
mod named_table;
pub(crate) use counter::update_counter_record;
pub use fixation::DetachedFixation;
pub use fixation::ProcessFixations;
pub(crate) use fixation::{FixationLock, FixingProcs};
pub(crate) use fixdel::{FixedDeletionState, FixedDeletions};
pub use named_table::{RenameNameLocks, init_db, meta_name_tab_lookup};
pub(crate) use named_table::{insert_named_tab, meta_name_tab_lock, remove_named_tab};

impl Db {
    /// Create a table with scheduler reference numbers and link it into its owner's list before
    /// publishing its name. The owner callback unlinks the table when name publication fails.
    ///
    /// # Safety
    /// The caller must be a normal scheduler. The callback must maintain the owner's list
    /// under its status lock and confine all access to this table to normal schedulers.
    // Port of erts/emulator/beam/erl_db.c (db_create_table) and erl_binary.h
    // (erts_create_magic_binary_x), OTP-29.1.1.
    pub unsafe fn create_with_magic_ref_numbers(
        &self,
        tables: &SchedulerTables,
        cursor: &mut EtsAllCursor,
        options: TableOptions,
        refn: [u32; 3],
        mut owner_tables: impl FnMut(&TableLock, bool) -> Result<(), EtsError>,
    ) -> Result<Tid, EtsError> {
        debug_assert_ne!(arinsal_erts_process::erts_get_scheduler_id(), 0);
        let (shared, table_lock) = SharedTable::new(options, Some(refn))?;
        tables.save_sched_table(&table_lock);
        let tid = Tid(shared.clone());
        if let Err(error) = owner_tables(&table_lock, true) {
            shared.clear_table_pointer();
            tables.remove_sched_table(&table_lock, cursor);
            return Err(error);
        }
        if options.named_table && !insert_named_tab(options.name, &table_lock, false) {
            shared.clear_table_pointer();
            tables.remove_sched_table(&table_lock, cursor);
            owner_tables(&table_lock, false)?;
            return Err(EtsError::NameTaken);
        }
        Ok(tid)
    }
}

impl StoredTerm {
    /// The validated key field of a stored table object.
    // Port of erts/emulator/beam/erl_db_util.h (GETKEY), OTP-29.1.1.
    #[inline]
    pub(crate) fn key(&self, keypos: usize) -> Term {
        let tuple = self.term();
        // SAFETY: An ETS row owns its live tuple. The arity bounds the read even for
        // callers using the Rust API, where TableOptions is mutable. Compressed rows
        // retain the key as a term in that same tuple position.
        unsafe {
            let tpl = (tuple.tagged_word() & !7) as *const u64;
            let arity = (tpl.read() >> 6) as usize;
            assert!((1..=arity).contains(&keypos), "validated key position");
            Term::from_raw_bits(tpl.add(keypos).read())
        }
    }
}

/// `DbTableCommon.btid`: the table's `Binary *` without a count of its own. The count that
/// `make_btid` takes belongs to the table (the `TableLock`), and `free_dbtable` releases it after
/// the table left the scheduler list, so the pointer is valid wherever a table is reachable.
// Port of erts/emulator/beam/erl_db.c (`make_btid`, `free_dbtable`), OTP-29.1.1.
#[derive(Clone, Copy)]
pub(crate) struct TableBtid(arinsal_term::MagicBinPtr);

impl TableBtid {
    pub(crate) fn new(btid: &arinsal_term::MagicBin) -> Self {
        Self(arinsal_term::MagicBin::uncounted(btid))
    }

    /// `erts_refc_inc(&tb->common.btid->intern.refc, 1)` (`make_tid`, `fix_table_locked`).
    pub(crate) fn retain(self) -> arinsal_term::MagicBin {
        // SAFETY: a `TableBtid` is stored in a `Table` or names a table of the scheduler list;
        // both exist only while their `TableLock` holds the count taken by `make_btid`.
        unsafe { self.0.retain() }
    }
}

/// Take a table reference while the scheduler list owns it, or before tid_clear under
/// the table's write lock.
// Port of erts/emulator/beam/erl_db.c (table_inc_refc), OTP-29.1.1.
pub(crate) fn retain_table(table: &TableLock) -> Arc<TableLock> {
    let table = std::ptr::from_ref(table);
    // SAFETY: every TableLock is Arc-allocated. The calling scheduler retains an existing
    // list reference or holds the lock that prevents tid_clear and list removal.
    unsafe {
        Arc::increment_strong_count(table);
        Arc::from_raw(table)
    }
}

impl TableLock {
    pub(crate) fn rwlock(
        &self,
    ) -> std::pin::Pin<&crate::rwmtx::RwMtxLock<crate::Table, AtomicUsize, true>> {
        // SAFETY: the table stays in its published allocation until thread-progress reclamation.
        unsafe { std::pin::Pin::new_unchecked(&self.lock) }
    }
}

/// Intrusive `DbTable.common.all` or `DbTable.common.owned` links.
// Port of erts/emulator/beam/erl_db.c (`save_sched_table`, `save_owned_table`), OTP-29.1.1.
pub(crate) struct TableListLinks {
    prev: AtomicPtr<TableLock>,
    next: AtomicPtr<TableLock>,
}

/// The nullable, non-owning `DbTable *` indirection stored in an ETS tid magic binary.
// Port of erts/emulator/beam/erl_db.c (`make_btid`, `btid2tab`, `tid_clear`), OTP-29.1.1.
#[repr(transparent)]
pub(crate) struct TablePointer(AtomicPtr<TableLock>);

impl TablePointer {
    /// Create the NULL indirection before publishing the table.
    pub(crate) const fn new() -> Self {
        Self(AtomicPtr::new(std::ptr::null_mut()))
    }

    /// Publish the table allocation; the table-list edges own its lifetime.
    // Port of erts/emulator/beam/erl_db.c (`make_btid`, `tid_clear`), OTP-29.1.1.
    pub(crate) fn store(&self, table: Option<&Arc<TableLock>>) {
        self.0.store(
            table.map_or(std::ptr::null_mut(), |table| Arc::as_ptr(table).cast_mut()),
            Ordering::Release,
        );
    }

    /// Atomically unlink the table identity and report whether it was published.
    // Port of erts/emulator/beam/erl_db.c (tid_clear), OTP-29.1.1.
    pub(crate) fn clear(&self, table: &TableLock) -> bool {
        let previous = self.0.swap(std::ptr::null_mut(), Ordering::Release);
        assert!(previous.is_null() || std::ptr::eq(previous, table));
        !previous.is_null()
    }

    /// Read the table pointer without acquiring a reference.
    // Port of erts/emulator/beam/erl_db.c (`btid2tab`, `tid2tab`), OTP-29.1.1.
    pub(crate) fn read(&self) -> Option<&TableLock> {
        let ptr = self.0.load(Ordering::Acquire);
        // SAFETY: live tables remain allocated by their ETS list references through deletion.
        // At deletion completion, the final reference is released by the scheduler later-op only
        // after thread progress, so a scheduler that read this pointer can use it until its next
        // managed progress point. Callers take the table lock and inspect its delete state before
        // performing a table operation.
        unsafe { ptr.as_ref() }
    }

    /// Read the table pointer for a scheduler-local `db_get_table_aux`; dereferencing it carries
    /// the same thread-progress argument as [`Self::read`].
    // Port of erts/emulator/beam/erl_db.c (`btid2tab`, `tid2tab`), OTP-29.1.1.
    #[inline]
    pub(crate) fn pointer(&self) -> Option<std::ptr::NonNull<TableLock>> {
        std::ptr::NonNull::new(self.0.load(Ordering::Acquire))
    }

    /// Whether `tid_clear` has published NULL.
    // Port of erts/emulator/beam/erl_db.c (`db_table_tid_destructor`), OTP-29.1.1.
    pub(crate) fn is_null(&self) -> bool {
        self.0.load(Ordering::Acquire).is_null()
    }
}

/// Move the deleting table's retained reference to the scheduler's thread-progress later-op.
// Port of erts/emulator/beam/erl_db.c (`schedule_free_dbtable`), OTP-29.1.1.
pub fn defer_table_drop(table: Arc<TableLock>) -> (*mut (), *mut ErtsThrPrgrLaterOp) {
    let table = Arc::into_raw(table).cast_mut();
    // SAFETY: the raw Arc reference above owns the allocation until the later-op callback drops it.
    let later_op = unsafe { std::ptr::addr_of_mut!((*table).retire_lop) };
    (table.cast(), later_op)
}

/// Release the retained table allocation after the scheduler's thread-progress wait.
// Port of erts/emulator/beam/erl_db.c (`free_dbtable`), OTP-29.1.1.
pub fn free_dbtable_after_thread_progress(data: *mut ()) {
    // SAFETY: `data` is the exact `Arc::into_raw` pointer produced by `defer_table_drop`, and the
    // scheduler invokes this callback once after all schedulers pass a thread-progress point.
    drop(unsafe { Arc::from_raw(data.cast::<TableLock>()) });
}

impl TableListLinks {
    /// Create an unlinked table-list node.
    pub(crate) const fn new() -> Self {
        Self {
            prev: AtomicPtr::new(std::ptr::null_mut()),
            next: AtomicPtr::new(std::ptr::null_mut()),
        }
    }

    /// Retain the next table under the list's caller-held synchronization.
    // Port of erts/emulator/beam/erl_db.c (`save_sched_table`, `save_owned_table`), OTP-29.1.1.
    pub(crate) fn next(&self) -> Option<Arc<TableLock>> {
        let ptr = self.next.load(Ordering::Acquire);
        if ptr.is_null() {
            return None;
        }
        // SAFETY: each non-null next pointer owns one Arc strong reference; caller synchronization
        // prevents that edge from being replaced while this reference is acquired.
        unsafe { Arc::increment_strong_count(ptr) };
        // SAFETY: the increment above creates this independently owned Arc reference.
        Some(unsafe { Arc::from_raw(ptr) })
    }

    /// Retain the previous table under the list's caller-held synchronization.
    // Port of erts/emulator/beam/erl_db.c (`save_sched_table`, `save_owned_table`), OTP-29.1.1.
    pub(crate) fn prev(&self) -> Option<Arc<TableLock>> {
        let ptr = self.prev.load(Ordering::Acquire);
        if ptr.is_null() {
            return None;
        }
        // SAFETY: every node is retained by an incoming next edge in the ring; caller
        // synchronization protects the ring while the previous node's Arc reference is acquired.
        unsafe { Arc::increment_strong_count(ptr) };
        // SAFETY: the increment above creates this independently owned Arc reference.
        Some(unsafe { Arc::from_raw(ptr) })
    }

    /// Set the previous pointer. Its target remains live through the ring's next edges.
    // Port of erts/emulator/beam/erl_db.c (`save_sched_table`, `save_owned_table`), OTP-29.1.1.
    pub(crate) fn set_prev(&self, table: Option<&Arc<TableLock>>) {
        let ptr = table.map_or(std::ptr::null_mut(), |table| Arc::as_ptr(table).cast_mut());
        self.prev.store(ptr, Ordering::Release);
    }

    /// Replace the owning next edge while the caller holds the list's synchronization.
    // Port of erts/emulator/beam/erl_db.c (`save_sched_table`, `save_owned_table`, `delete_owned_table`), OTP-29.1.1.
    pub(crate) fn set_next(&self, table: Option<&Arc<TableLock>>) {
        let ptr = table.map_or(std::ptr::null_mut(), |table| {
            let ptr = Arc::as_ptr(table);
            // SAFETY: this increments the Arc strong count owned by the new intrusive edge.
            unsafe { Arc::increment_strong_count(ptr) };
            ptr.cast_mut()
        });
        let old = self.next.swap(ptr, Ordering::AcqRel);
        if !old.is_null() {
            // SAFETY: the old edge owned exactly one strong reference, which the swap removed.
            drop(unsafe { Arc::from_raw(old) });
        }
    }

    /// Break the outgoing owning edge during table teardown.
    // Port of erts/emulator/beam/erl_db.c (`remove_sched_table`, `delete_owned_table`), OTP-29.1.1.
    pub(crate) fn clear(&self) {
        self.prev.store(std::ptr::null_mut(), Ordering::Release);
        self.set_next(None);
    }
}

/// Retain the `DbTable *` value read from `ERTS_PSD_ETS_OWNED_TABLES` as a direct table identity.
///
/// # Safety
/// `address` must be a live `TableLock` Arc allocation held by the owner's list while this
/// function takes a strong reference.
// Port of erts/emulator/beam/erl_db.c (`ERTS_PSD_ETS_OWNED_TABLES`, `GET_OWNED_TABLE`), OTP-29.1.1.
pub unsafe fn owned_table_from_address(address: usize) -> Option<OwnedTable> {
    let table = address as *const TableLock;
    if table.is_null() {
        return None;
    }
    // SAFETY: the caller guarantees the list's owning edge keeps this Arc allocation live.
    unsafe { Arc::increment_strong_count(table) };
    // SAFETY: the increment above transfers one strong count to this Arc handle.
    Some(OwnedTable::from_arc(unsafe { Arc::from_raw(table) }))
}
