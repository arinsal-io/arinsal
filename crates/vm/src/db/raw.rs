//! Raw ETS table-pointer access, kept at the boundary where erts stores `DbTable *` values.

use crate::db::{
    Db, DbTable, DbTableCommon, DbTablePtr, EtsAllCursor, EtsError, InsertListInfo,
    SchedulerTables, SharedTable, StoredTerm, TableOptions, Tid,
};
use arinsal_alloc::typed::{ErtsAlcType, erts_alloc_enomem, erts_alloc_fnf, erts_free};
use arinsal_drv::misc_aux_work::erts_schedule_thr_prgr_later_cleanup_op_from_thread;
use arinsal_term::{Atom, MagicBin, Term};
use std::cell::Cell;
use std::ptr::NonNull;
use std::sync::atomic::{AtomicPtr, AtomicU64, Ordering, fence};

mod counter;
mod fixation;
mod fixdel;
pub(in crate::db) mod hash_table;
mod named_table;
pub(in crate::db) use counter::update_counter_record;
pub use fixation::ProcessFixations;
pub(in crate::db) use fixation::db_init_fixlock;
pub(crate) use fixation::{DbFixation, FixingProcs, SIZEOF_DB_FIXATION};
pub(in crate::db) use fixdel::{FixedDeletionState, FixedDeletions};
pub(crate) use hash_table::erts_ets_hash_sizeof_ext_segtab;
mod suffix;
mod table_lock;
pub use named_table::{RenameNameLocks, init_db, meta_name_tab_lookup};
pub(in crate::db) use named_table::{insert_named_tab, meta_name_tab_lock, remove_named_tab};
pub(in crate::db) use suffix::DbTableSuffix;
pub(super) use table_lock::db_init_rwlock;
pub use table_lock::{TableGuard, TableReadGuard, TableWriteGuard};

pub(in crate::db) fn load_name(name: &AtomicU64) -> Atom {
    // SAFETY: ets_new_2 and ets_rename_2 store only tagged atom terms.
    unsafe { Term::from_raw_bits(name.load(Ordering::Relaxed)) }
        .as_atom()
        .expect("common.the_name is an atom")
}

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
        mut owner_tables: impl FnMut(&DbTable, bool) -> Result<(), EtsError>,
    ) -> Result<Tid, EtsError> {
        debug_assert_ne!(arinsal_erts_process::erts_get_scheduler_id(), 0);
        let (shared, tb) = SharedTable::new(options, Some(refn))?;
        let table = tb.table();
        tables.save_sched_table(table);
        let tid = Tid(shared);
        let unlink = |tables: &SchedulerTables, cursor: &mut EtsAllCursor| {
            // tid_clear: this scheduler created the table, so it removes it from its list.
            table.tid_clear().expect("a new table is published");
            tables.remove_sched_table(table, cursor);
        };
        if let Err(error) = owner_tables(table, true) {
            unlink(tables, cursor);
            table.table_dec_refc();
            return Err(error);
        }
        if options.named_table && !insert_named_tab(options.name, table, false) {
            unlink(tables, cursor);
            owner_tables(table, false)?;
            table.table_dec_refc();
            return Err(EtsError::NameTaken);
        }
        Ok(tid)
    }
}

impl StoredTerm {
    /// The validated key field of a stored table object.
    // Port of erts/emulator/beam/erl_db_util.h (GETKEY), OTP-29.1.1.
    #[inline]
    pub(in crate::db) fn key(&self, keypos: usize) -> Term {
        // SAFETY: An ETS row owns its live tuple (`dbterm.tpl` immediately follows the
        // `StoredTerm` header), and every insert/update validates `keypos <= arity` against
        // the immutable `DbTableCommon.keypos`. Compressed rows retain the key as a term in
        // that same tuple position.
        unsafe {
            let tpl = std::ptr::from_ref(self).wrapping_add(1).cast::<u64>();
            debug_assert!(
                (1..=(tpl.read() >> 6) as usize).contains(&keypos),
                "validated key position"
            );
            Term::from_raw_bits(tpl.add(keypos).read())
        }
    }
}

/// `DbTableCommon.btid`: the table's `Binary *` without a count of its own. The count that
/// `make_btid` takes belongs to the table (the `DbTable`), and `free_dbtable` releases it after
/// the table left the scheduler list, so the pointer is valid wherever a table is reachable.
// Port of erts/emulator/beam/erl_db.c (`make_btid`, `free_dbtable`), OTP-29.1.1.
#[derive(Clone, Copy)]
pub(in crate::db) struct TableBtid(arinsal_term::MagicBinPtr);

impl TableBtid {
    pub(in crate::db) fn new(btid: &arinsal_term::MagicBin) -> Self {
        Self(arinsal_term::MagicBin::uncounted(btid))
    }

    /// `erts_refc_inc(&tb->common.btid->intern.refc, 1)` (`make_tid`, `fix_table_locked`).
    pub(in crate::db) fn retain(self) -> arinsal_term::MagicBin {
        // SAFETY: a `TableBtid` is stored in a `Table` or names a table of the scheduler list;
        // both exist only while their `DbTable` holds the count taken by `make_btid`.
        unsafe { self.0.retain() }
    }
}

/// `erts_refc_inc(&tb->common.refc, 1)`: a new holder of the `DbTable *` (a table list).
// Port of erts/emulator/beam/erl_db.c (save_sched_table, save_owned_table), OTP-29.1.1.
pub(in crate::db) fn table_inc_refc(table: &DbTable) {
    table.common().refc.fetch_add(1, Ordering::Relaxed);
}

/// Drop one table reference; the last one schedules the free after thread progress.
// Port of erts/emulator/beam/erl_db.c (table_dec_refc) and erl_bits.h (erts_refc_dectest),
// OTP-29.1.1.
pub(in crate::db) fn table_dec_refc(table: &DbTable, min_val: isize) {
    let val = table.common().refc.fetch_sub(1, Ordering::Release) - 1;
    debug_assert!(val >= min_val, "ETS table refc {val} below {min_val}");
    if val == 0 {
        fence(Ordering::Acquire);
        schedule_free_dbtable(table);
    }
}

/// Queue `free_dbtable` for after every scheduler passed thread progress: a scheduler that read
/// the table pointer before `tid_clear` may use the table until its next progress point.
// Port of erts/emulator/beam/erl_db.c (schedule_free_dbtable), OTP-29.1.1.
fn schedule_free_dbtable(table: &DbTable) {
    debug_assert_eq!(table.common().refc.load(Ordering::Relaxed), 0);
    let tb = std::ptr::from_ref(table).cast_mut();
    erts_schedule_thr_prgr_later_cleanup_op_from_thread(
        free_dbtable,
        tb.cast(),
        table.release_suffix(),
        size_of::<DbTable>(),
    );
}

/// Release the table allocation, its locks and its `btid` count.
// Port of erts/emulator/beam/erl_db.c (free_dbtable), OTP-29.1.1.
fn free_dbtable(data: *mut ()) {
    let pointer = std::ptr::with_exposed_provenance_mut::<DbTable>(data.addr());
    let table = NonNull::new(pointer).expect("live ETS table allocation");
    // SAFETY: `data` is the `DbTable *` initialized by `db_alloc_table`.
    // Its refc reached zero, so no list, tid or deletion holds it, and the scheduled thread
    // progress has passed every reader that loaded the pointer before `tid_clear`.
    unsafe { table.as_ptr().drop_in_place() };
    erts_free(ErtsAlcType::DB_TABLE, table.cast());
}

// SAFETY: the trapped process alone takes and supplies local state. Helpers access only
// continuation_state under the owning table's write lock; the result is atomic.
unsafe impl Sync for InsertListInfo {}

/// A table's counted pointer to the list-insert magic payload, protected by its rwlock.
// Port of erts/emulator/beam/erl_db.c (ets_insert_2_list_driver, cancel_trap_continuation), OTP-29.1.1.
#[repr(transparent)]
pub(in crate::db) struct InsertListContinuation(Cell<Option<NonNull<InsertListInfo>>>);

impl InsertListContinuation {
    pub(in crate::db) const fn new() -> Self {
        Self(Cell::new(None))
    }

    pub(in crate::db) fn get(&self) -> Option<&InsertListInfo> {
        let payload = self.0.get()?;
        // SAFETY: callers hold the table lock and the table owns a count on the binary.
        Some(unsafe { payload.as_ref() })
    }

    pub(in crate::db) fn install(&self, owner: MagicBin) {
        debug_assert!(self.0.get().is_none());
        let payload = owner.payload_ptr().expect("list insert magic payload");
        self.0.set(Some(payload));
        std::mem::forget(owner);
    }

    pub(in crate::db) fn clear(&self) {
        if let Some(payload) = self.0.take() {
            // SAFETY: install transferred the table's count and this call removed its pointer.
            drop(unsafe { MagicBin::from_payload_ptr_held(payload) });
        }
    }
}

impl Drop for InsertListContinuation {
    fn drop(&mut self) {
        self.clear();
    }
}

/// Free a table of a stopped scheduler's list at emulator teardown, when no thread can reach it.
pub(in crate::db) fn free_stopped_table(table: &DbTable) {
    table.common().refc.store(0, Ordering::Relaxed);
    table.release_suffix();
    free_dbtable(std::ptr::from_ref(table).cast_mut().cast());
}

/// Allocate a `DbTable` (`erts_db_alloc(ERTS_ALC_T_DB_TABLE, ...)`), write its common part and
/// let `common.meth->db_create` build the backend member in place; `free_dbtable` frees it.
// Port of erts/emulator/beam/erl_db.c (ets_new_2), OTP-29.1.1.
pub(in crate::db) fn db_alloc_table(common: DbTableCommon, number_of_locks: usize) -> DbTablePtr {
    const { assert!(align_of::<DbTable>() <= align_of::<usize>()) };
    let size = size_of::<DbTable>();
    let allocation = erts_alloc_fnf(ErtsAlcType::DB_TABLE, size)
        .unwrap_or_else(|_| erts_alloc_enomem(ErtsAlcType::DB_TABLE, size))
        .cast::<DbTable>();
    // The later-op and shutdown recover the writable allocation pointer from its address.
    allocation.as_ptr().expose_provenance();
    // SAFETY: the allocator returned a word-aligned, unpublished block of the table's size.
    // The common part is written first; `db_create` initializes the suffix (an `UnsafeCell`,
    // so the same layout as `MaybeUninit<DbTableSuffix>`) before the table is published. The
    // table is kept at this address until `free_dbtable` runs after thread progress.
    unsafe {
        let table = allocation.as_ptr();
        std::ptr::addr_of_mut!((*table).common).write(common);
        let common = &*std::ptr::addr_of!((*table).common);
        let suffix = &mut *std::ptr::addr_of_mut!((*table).suffix)
            .cast::<std::mem::MaybeUninit<DbTableSuffix>>();
        (common.meth.db_create)(suffix, common, number_of_locks);
    }
    // The initial `common.refc` (alive + deletion) keeps the allocation until `free_dbtable`.
    DbTablePtr(allocation)
}

// SAFETY: `release` is written after the last reference was dropped. Fixation state is
// protected by fixlock or the table write lock. The other fields are atomic or immutable.
unsafe impl Sync for DbTableCommon {}

/// Intrusive `DbTable.common.all` or `DbTable.common.owned` links. The list as a whole holds
/// one table reference (`save_sched_table`/`save_owned_table`); the links themselves count none.
// Port of erts/emulator/beam/erl_db_util.h (DbTableList), OTP-29.1.1.
#[repr(C)]
pub(in crate::db) struct TableListLinks {
    next: AtomicPtr<DbTable>,
    prev: AtomicPtr<DbTable>,
}

/// The nullable, non-owning `DbTable *` indirection stored in an ETS tid magic binary.
// Port of erts/emulator/beam/erl_db.c (`make_btid`, `btid2tab`, `tid_clear`), OTP-29.1.1.
#[repr(transparent)]
pub(in crate::db) struct TablePointer(AtomicPtr<DbTable>);

impl TablePointer {
    /// Create the NULL indirection before publishing the table.
    pub(in crate::db) const fn new() -> Self {
        Self(AtomicPtr::new(std::ptr::null_mut()))
    }

    /// Publish the table pointer; the table's refc keeps the allocation.
    // Port of erts/emulator/beam/erl_db.c (`make_btid`, `tid_clear`), OTP-29.1.1.
    pub(in crate::db) fn store(&self, table: Option<&DbTable>) {
        self.0.store(
            table.map_or(std::ptr::null_mut(), |table| {
                std::ptr::from_ref(table).cast_mut()
            }),
            Ordering::Release,
        );
    }

    /// Atomically unlink the table identity and report whether it was published.
    // Port of erts/emulator/beam/erl_db.c (tid_clear), OTP-29.1.1.
    pub(in crate::db) fn clear(&self, table: &DbTable) -> bool {
        let previous = self.0.swap(std::ptr::null_mut(), Ordering::Release);
        assert!(previous.is_null() || std::ptr::eq(previous, table));
        !previous.is_null()
    }

    /// Read the table pointer without acquiring a reference.
    // Port of erts/emulator/beam/erl_db.c (`btid2tab`, `tid2tab`), OTP-29.1.1.
    pub(in crate::db) fn read(&self) -> Option<&DbTable> {
        let ptr = self.0.load(Ordering::Acquire);
        // SAFETY: a published table holds its "alive" refc until `tid_clear`, and the free
        // after the last `table_dec_refc` waits for thread progress, so a scheduler that read this pointer can use it until its next
        // managed progress point. Callers take the table lock and inspect its delete state before
        // performing a table operation.
        unsafe { ptr.as_ref() }
    }

    /// Read the table pointer for a scheduler-local `db_get_table_aux`; dereferencing it carries
    /// the same thread-progress argument as [`Self::read`].
    // Port of erts/emulator/beam/erl_db.c (`btid2tab`, `tid2tab`), OTP-29.1.1.
    #[inline]
    pub(in crate::db) fn pointer(&self) -> Option<std::ptr::NonNull<DbTable>> {
        std::ptr::NonNull::new(self.0.load(Ordering::Acquire))
    }

    /// Whether `tid_clear` has published NULL.
    // Port of erts/emulator/beam/erl_db.c (`db_table_tid_destructor`), OTP-29.1.1.
    pub(in crate::db) fn is_null(&self) -> bool {
        self.0.load(Ordering::Acquire).is_null()
    }
}

impl TableListLinks {
    /// Create an unlinked table-list node.
    pub(in crate::db) const fn new() -> Self {
        Self {
            prev: AtomicPtr::new(std::ptr::null_mut()),
            next: AtomicPtr::new(std::ptr::null_mut()),
        }
    }

    /// The next table, under the list's caller-held synchronization.
    pub(in crate::db) fn next(&self) -> Option<&DbTable> {
        // SAFETY: a linked table is held by its list's refc until it is unlinked, which needs
        // the same synchronization (creating scheduler, owner STATUS lock) the caller holds.
        unsafe { self.next.load(Ordering::Acquire).as_ref() }
    }

    /// The previous table, under the list's caller-held synchronization.
    pub(in crate::db) fn prev(&self) -> Option<&DbTable> {
        // SAFETY: as for `next`.
        unsafe { self.prev.load(Ordering::Acquire).as_ref() }
    }

    pub(in crate::db) fn set_prev(&self, table: Option<&DbTable>) {
        self.prev.store(link(table), Ordering::Release);
    }

    pub(in crate::db) fn set_next(&self, table: Option<&DbTable>) {
        self.next.store(link(table), Ordering::Release);
    }

    /// Unlink both edges (`remove_sched_table`, `delete_owned_table`).
    pub(in crate::db) fn clear(&self) {
        self.prev.store(std::ptr::null_mut(), Ordering::Release);
        self.next.store(std::ptr::null_mut(), Ordering::Release);
    }
}

fn link(table: Option<&DbTable>) -> *mut DbTable {
    table.map_or(std::ptr::null_mut(), |table| {
        std::ptr::from_ref(table).cast_mut()
    })
}

/// The `DbTable *` stored in `ERTS_PSD_ETS_OWNED_TABLES`, or NULL.
///
/// # Safety
/// `address` must be 0 or a table the owner's list still holds, read under its STATUS lock, or
/// the table of a deletion that has not finished `free_table_continue`.
// Port of erts/emulator/beam/erl_db.c (`ERTS_PSD_ETS_OWNED_TABLES`, `GET_OWNED_TABLE`), OTP-29.1.1.
pub unsafe fn owned_table_from_address(address: usize) -> Option<DbTablePtr> {
    NonNull::new(address as *mut DbTable).map(DbTablePtr)
}

impl DbTablePtr {
    pub(in crate::db) fn from_ref(table: &DbTable) -> Self {
        Self(NonNull::from(table))
    }

    /// The table this `DbTable *` names, for as long as its holder keeps it.
    #[inline(always)]
    pub fn table<'a>(self) -> &'a DbTable {
        // SAFETY: a `DbTablePtr` is built from a table that a refc holder keeps (creation,
        // owner list, deletion, scheduler list removal), or read by `tid2tab`, `btid2tab` or
        // the name table for a BIF on a normal scheduler, which keeps it until it returns: the
        // table is freed only by a later-op after that scheduler's thread progress.
        unsafe { self.0.as_ref() }
    }

    /// Run the BIF body on the table.
    #[inline(always)]
    pub(crate) fn with<R>(self, body: impl FnOnce(&DbTable) -> R) -> R {
        body(self.table())
    }
}

// SAFETY: a `DbTable *` is passed between schedulers (scheduled_remove_sched_table) as in erts.
unsafe impl Send for DbTablePtr {}
