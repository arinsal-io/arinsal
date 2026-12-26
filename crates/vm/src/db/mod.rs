//! ETS storage, the table methods and match specifications.
// Port of erts/emulator/beam/erl_db.c, OTP-29.1.1.

/// The counters of an `ets:info` snapshot: `ERTS_DB_TABLE_NITEMS_COUNTER_ID` and
/// `ERTS_DB_TABLE_MEM_COUNTER_ID`, the bytes of everything the table allocated through
/// `erts_db_alloc`.
#[derive(Clone, Copy, Debug)]
pub struct CounterValues {
    /// Number of objects.
    pub size: isize,
    /// Bytes of memory.
    pub memory_bytes: isize,
}

/// `ets:info(T, memory)` is the byte counter rounded up to words.
// Port of erts/emulator/beam/erl_db.c (table_info, ets_info_1, ets_info_2), OTP-29.1.1.
pub fn memory_words_of(bytes: isize) -> isize {
    (bytes + size_of::<isize>() as isize - 1) / size_of::<isize>() as isize
}

/// `ERTS_DB_TABLE_NITEMS_COUNTER_ID` (erl_db_util.h).
pub const NITEMS_COUNTER_ID: usize = 0;
/// `sizeof(DbTable) / sizeof(Uint)`, reported by `erts_debug:get_internal_state(DbTable_words)`.
// Port of erts/emulator/beam/erl_bif_info.c (erts_debug_get_internal_state_1), OTP-29.1.1.
pub const DB_TABLE_WORDS: usize = size_of::<DbTable>() / size_of::<u64>();
/// `ERTS_DB_TABLE_MEM_COUNTER_ID` (erl_db_util.h).
pub const MEM_COUNTER_ID: usize = 1;

// Port of erts/emulator/beam/erl_db.c (erts_ets_misc_mem_size), OTP-29.1.1.
static ETS_MISC_MEM_SIZE: AtomicUsize = AtomicUsize::new(0);

// Port of erts/emulator/beam/erl_db.c (init_db), OTP-29.1.1.
static ERTS_ETS_RWMTX_SPIN_COUNT: std::sync::atomic::AtomicI32 =
    std::sync::atomic::AtomicI32::new(-1);

/// `ErtsDbSpinCount` (erl_db.h): the `-zebwt` ETS busy wait level `init_db` turns into
/// `erts_ets_rwmtx_spin_count`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ErtsDbSpinCount {
    /// `ERTS_DB_SPNCNT_NONE` (`none`).
    None,
    /// `ERTS_DB_SPNCNT_VERY_LOW` (`very_short`).
    VeryLow,
    /// `ERTS_DB_SPNCNT_LOW` (`short`).
    Low,
    /// `ERTS_DB_SPNCNT_NORMAL` (`medium`).
    Normal,
    /// `ERTS_DB_SPNCNT_HIGH` (`long`).
    High,
    /// `ERTS_DB_SPNCNT_VERY_HIGH` (`very_long`).
    VeryHigh,
    /// `ERTS_DB_SPNCNT_EXTREMELY_HIGH` (`extremely_long`).
    ExtremelyHigh,
}

// Port of erts/emulator/beam/erl_db.c:447-449 (user_requested_db_max_tabs,
// erts_ets_realloc_always_moves, erts_ets_always_compress), OTP-29.1.1: set by erl_start
// (`ERL_MAX_ETS_TABLES`, `-e`, `-r`, `-ec`) before `init_db`.
pub(crate) static USER_REQUESTED_DB_MAX_TABS: std::sync::atomic::AtomicI32 =
    std::sync::atomic::AtomicI32::new(0);
pub(crate) static ERTS_ETS_REALLOC_ALWAYS_MOVES: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);
/// `db_max_tabs`: the ETS table limit `init_db` derives from `user_requested_db_max_tabs`;
/// sizes `meta_name_tab`.
// Port of erts/emulator/beam/erl_db.c:420 (db_max_tabs), OTP-29.1.1.
static DB_MAX_TABS: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(0);

/// `erts_db_get_max_tabs()`: `erlang:system_info(ets_limit)`.
// Port of erts/emulator/beam/erl_db.c (erts_db_get_max_tabs), OTP-29.1.1.
pub(crate) fn erts_db_get_max_tabs() -> i32 {
    DB_MAX_TABS.load(AtomicOrdering::Relaxed)
}

pub(crate) static ERTS_ETS_ALWAYS_COMPRESS: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

fn ets_rwmtx_spin_count() -> i32 {
    ERTS_ETS_RWMTX_SPIN_COUNT.load(AtomicOrdering::Relaxed)
}

/// Bytes tracked for ETS allocations served by allocators other than `ets_alloc`.
// Port of erts/emulator/beam/erl_db.c (erts_get_ets_misc_mem_size), OTP-29.1.1.
pub fn erts_get_ets_misc_mem_size() -> usize {
    std::sync::atomic::fence(AtomicOrdering::SeqCst);
    ETS_MISC_MEM_SIZE.load(AtomicOrdering::Relaxed)
}

// Port of erts/emulator/beam/erl_db_util.h (DB_LOCK_FREE, META_DB_LOCK_FREE), OTP-29.1.1.
#[inline(always)]
fn db_lock_free() -> bool {
    arinsal_erts_process::unique::normal_scheduler_count() == 1
}

mod catree;
mod db_alloc;
mod lookup_heap;
pub(in crate::db) use self::lockless::LOOKUPS_NONE;
use self::lockless::{LOOKUPS_LOCKED, LOOKUPS_OWNER};
pub(crate) use self::lookup_heap::{LockedHeap, LocklessHeap};
pub(crate) use self::owned_tables::db_info;
use self::table_method::{DB_CATREE, DB_HASH, DB_TREE};
pub(crate) use self::table_method::{
    DbSelectContinue, DbSelectModify, DbSelectModifyContinue, DbTableMethod,
};
use self::table_ref::finalize_table_tid;
pub use self::table_ref::{DbTablePtr, NewTable, Tid};
pub(in crate::db) use self::table_ref::{SharedTable, TableReference};
pub(crate) use self::update_handle::DbUpdateHandle;
pub(in crate::db) use self::update_handle::DbUpdateU;
use db_alloc::erts_db_alc_mem_update;
mod dbterm;
pub mod flxctr;
mod hash;
mod hash_select;
mod sched_tables;
pub use sched_tables::{EtsAllCursor, SchedulerTables};
pub(crate) use sched_tables::{erts_db_foreach_table, erts_db_foreach_thr_prgr_offheap};
pub mod match_spec;
pub use hash_select::{Chunk, HASH_SELECT_ITERATIONS, HashScanEnd, IterSafety, SelectModify};
pub mod raw;
pub use raw::init_db;
pub use raw::{TableGuard, TableReadGuard, TableWriteGuard};
mod tree;
mod tree_select;
#[cfg(test)]
use arinsal_drv as _;
use catree::CATree;
#[cfg(test)]
use dbterm::TreePrefix;
use dbterm::raw_lockless::HashWriter;
pub(in crate::db) use dbterm::{
    DbTerm, DbUpdateTerm, HashDbTerm, HashPrefix, Prefix, StoredTerm, TreeDbTerm,
};
use dbterm::{HASH_DBTERM_OFFSET, TREE_DBTERM_OFFSET};
use tree::{Node, TreeRoot};
pub use tree_select::{
    SavedKey, ScanPosition, TREE_SELECT_ITERATIONS, TreeModifyEnd, TreeScanEnd, past_end_condition,
};

use arinsal_arith::{ArithError, big};
use arinsal_term::raw::Tuple;
use arinsal_term::{
    Atom, HeapAlloc, HeapReservation, MagicBin, ProcessHeapHandle, Term, TermBuilder, TermError,
    VecHeap, atoms, cmp, copy_term, exact_eq,
};
use std::cell::{Cell, UnsafeCell};
use std::sync::atomic::{AtomicU16, AtomicU32, AtomicU64, AtomicUsize, Ordering as AtomicOrdering};

use hash::{HashStorage, ets_hash};

/// ETS table kind.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TableType {
    /// One object per exact key.
    Set,
    /// One object per ordered (loose) key.
    OrderedSet,
    /// Distinct objects per exact key.
    Bag,
    /// Repeated objects per exact key.
    DuplicateBag,
}

/// Access policy recorded for the VM to enforce.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Protection {
    /// Owner may read and write.
    Private,
    /// Anyone may read; owner may write.
    Protected,
    /// Anyone may read and write.
    Public,
}

// Port of erts/emulator/beam/erl_db_util.h (DbTableCommon.status), OTP-29.1.1.
const DB_PRIVATE: u32 = 1 << 0;
const DB_PROTECTED: u32 = 1 << 1;
const DB_PUBLIC: u32 = 1 << 2;
const DB_DELETE: u32 = 1 << 3;
const DB_SET: u32 = 1 << 4;
const DB_BAG: u32 = 1 << 5;
const DB_DUPLICATE_BAG: u32 = 1 << 6;
const DB_ORDERED_SET: u32 = 1 << 7;
const DB_CA_ORDERED_SET: u32 = 1 << 8;
const DB_FINE_LOCKED: u32 = 1 << 9;
const DB_FREQ_READ: u32 = 1 << 10;
const DB_NAMED_TABLE: u32 = 1 << 11;
const DB_BUSY: u32 = 1 << 12;
const DB_EXPLICIT_LOCK_GRANULARITY: u32 = 1 << 13;
const DB_FINE_LOCKED_AUTO: u32 = 1 << 14;
/// `erts_debug:set_internal_state(ets_force_split, ..)`.
const DB_CATREE_FORCE_SPLIT: u32 = 1 << 31;
/// `erts_debug:set_internal_state(ets_debug_random_split_join, ..)`.
const DB_CATREE_DEBUG_RANDOM_SPLIT_JOIN: u32 = 1 << 30;
const DB_PROTECTION: u32 = DB_PRIVATE | DB_PROTECTED | DB_PUBLIC;
/// `what` of `db_get_table_aux`: the status bits a BIF needs (erl_db.h `DB_READ`, `DB_WRITE`,
/// `DB_INFO`).
pub const DB_READ: u32 = DB_PROTECTED | DB_PUBLIC;
/// See [`DB_READ`].
pub const DB_WRITE: u32 = DB_PUBLIC;
/// See [`DB_READ`].
pub const DB_INFO: u32 = DB_PROTECTION;

impl TableType {
    fn status_bits(self, fine_locked: bool) -> u32 {
        match self {
            Self::Set => DB_SET,
            Self::Bag => DB_BAG,
            Self::DuplicateBag => DB_DUPLICATE_BAG,
            Self::OrderedSet if fine_locked => DB_CA_ORDERED_SET,
            Self::OrderedSet => DB_ORDERED_SET,
        }
    }
}

impl Protection {
    fn status_bits(self) -> u32 {
        match self {
            Self::Private => DB_PRIVATE,
            Self::Protected => DB_PROTECTED,
            Self::Public => DB_PUBLIC,
        }
    }
}

/// ETS write concurrency request.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WriteConcurrency {
    /// No concurrent writer tuning.
    Disabled,
    /// Concurrent writes requested.
    Enabled,
    /// OTP `auto` tuning requested.
    Auto,
    /// OTP debug-only fixed hash lock count.
    Fixed(usize),
}

/// Validated table creation options.
#[derive(Clone, Copy, Debug)]
pub struct TableOptions {
    /// Table name, whether or not registered by it.
    pub name: Atom,
    /// Register the table under `name`.
    pub named_table: bool,
    /// Storage kind.
    pub table_type: TableType,
    /// One-based tuple position of the key.
    pub keypos: usize,
    /// Access policy for the VM.
    pub protection: Protection,
    /// Owner process identifier.
    pub owner: Term,
    /// Read concurrency hint.
    pub read_concurrency: bool,
    /// Write concurrency hint.
    pub write_concurrency: WriteConcurrency,
    /// Counter distribution hint.
    pub decentralized_counters: bool,
    /// Store non-key boxed elements in external term format.
    pub compressed: bool,
}

impl TableOptions {
    // Port of erts/emulator/beam/erl_db.c (ets_new_2), OTP-29.1.1.
    fn status_bits(&self) -> u32 {
        let fine_locked = self.write_concurrency != WriteConcurrency::Disabled;
        let concurrency = match self.write_concurrency {
            WriteConcurrency::Disabled => 0,
            WriteConcurrency::Enabled => DB_FINE_LOCKED,
            WriteConcurrency::Auto => DB_FINE_LOCKED | DB_FINE_LOCKED_AUTO,
            WriteConcurrency::Fixed(_) => DB_FINE_LOCKED | DB_EXPLICIT_LOCK_GRANULARITY,
        };
        self.protection.status_bits()
            | self.table_type.status_bits(fine_locked)
            | concurrency
            | if self.read_concurrency {
                DB_FREQ_READ
            } else {
                0
            }
            | if self.named_table { DB_NAMED_TABLE } else { 0 }
    }

    /// Whether record writers use a shared table lock and per-bucket locks.
    // Port of erts/emulator/beam/erl_db.c (db_lock, DB_FINE_LOCKED), OTP-29.1.1.
    pub fn is_fine_locked_hash(&self) -> bool {
        self.table_type != TableType::OrderedSet
            && self.write_concurrency != WriteConcurrency::Disabled
    }

    /// Apply the final lock and counter flags chosen by `ets_new_2` after it has parsed options.
    // Port of erts/emulator/beam/erl_db.c (ets_new_2), OTP-29.1.1: private tables clear both
    // DB_FINE_LOCKED and DB_FREQ_READ before lock initialization. The counter array is
    // decentralized only when fine locking is active and the option requested it.
    pub(crate) fn normalize_erts_lock_flags(&mut self) -> Result<(), EtsError> {
        if self.table_type == TableType::OrderedSet
            && matches!(self.write_concurrency, WriteConcurrency::Fixed(_))
        {
            // ets_new_2 rejects explicit hash lock granularity for either tree method.
            return Err(EtsError::BadArg);
        }
        if self.protection == Protection::Private {
            self.read_concurrency = false;
        }
        if self.protection == Protection::Private || db_lock_free() {
            self.write_concurrency = WriteConcurrency::Disabled;
        }
        self.decentralized_counters &= self.write_concurrency != WriteConcurrency::Disabled;
        Ok(())
    }
}

/// Errors to be translated to BIF exceptions by the VM.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum EtsError {
    /// Invalid argument, object, key, or option.
    BadArg,
    /// `badarg` with extended error information: the `cause` erts stores in
    /// `p->fvalue` (`EXI_*` in erts/emulator/beam/erl_db.c, OTP-29.1.1).
    BadArgCause(arinsal_term::Atom),
    /// No table has this identity.
    NoTable,
    /// The name is already registered.
    NameTaken,
    /// `DB_ERROR_SYSRES`: a term exceeds a system limit.
    SystemLimit,
    /// The table is busy with a trapped operation; the caller retries after helping it.
    Busy,
}

/// One `update_counter` operation, with an optional threshold reset.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CounterOp {
    /// One-based tuple element position.
    pub position: usize,
    /// Amount to add.
    pub increment: i64,
    /// Reset to the second value when crossing the first value.
    pub threshold: Option<(i64, i64)>,
}

/// Counter operation with integer term operands.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct BigCounterOp {
    /// One-based tuple element position.
    pub position: usize,
    /// Amount to add.
    pub increment: Term,
    /// Reset value when the operation crosses this threshold.
    pub threshold: Option<(Term, Term)>,
}

/// Result of `lookup_element/4` before the VM applies table-specific list shape.
pub enum ElementLookup {
    /// One value for set tables or several for bag tables.
    Values(Vec<Term>),
    /// The key was absent and the caller supplied a default.
    Default(Term),
}

impl From<TermError> for EtsError {
    fn from(value: TermError) -> Self {
        match value {
            TermError::SystemLimit => Self::SystemLimit,
            TermError::BadArg => Self::BadArg,
        }
    }
}

fn integer_is_negative(term: Term) -> bool {
    term.as_small()
        .map_or_else(|| term.is_negative_bignum(), |value| value < 0)
}

fn arithmetic_error(error: ArithError) -> EtsError {
    match error {
        ArithError::SystemLimit => EtsError::SystemLimit,
        ArithError::Badarith | ArithError::Badarg => EtsError::BadArg,
    }
}

// Port of erts/emulator/beam/erl_db_util.c (db_add_counter), OTP-29.1.1.
#[inline(always)]
fn db_add_counter<H: HeapAlloc>(
    old: Term,
    increment: Term,
    heap: &mut H,
) -> Result<Term, EtsError> {
    match (old.as_small(), increment.as_small()) {
        (Some(old), Some(increment)) => {
            let sum = old + increment;
            Ok(Term::small(sum).unwrap_or_else(|| TermBuilder::new(heap).int_from_i64(sum)))
        }
        _ => big::add(old, increment, heap).map_err(arithmetic_error),
    }
}

fn key_of(object: Term, keypos: usize) -> Result<Term, EtsError> {
    let tuple = Tuple::try_from(object).map_err(|_| EtsError::BadArg)?;
    tuple.get(keypos - 1).ok_or(EtsError::BadArg)
}

// Port of erts/emulator/beam/erl_db_hash.c (db_lookup_dbterm_hash) and erl_db_tree.c
// (db_lookup_dbterm_tree_common), OTP-29.1.1.
fn with_update_default<H: HeapAlloc, R>(
    heap: &mut H,
    keypos: usize,
    key: Term,
    default: Term,
    copy_to_table: impl FnOnce(Term) -> Result<R, EtsError>,
) -> Result<R, EtsError> {
    let tuple = arinsal_term::raw::Tuple::try_from(default)
        .ok()
        .filter(|tuple| tuple.arity() >= keypos)
        .ok_or(EtsError::BadArgCause(arinsal_term::atoms::DEFAULT))?;
    tuple.with_element_on_heap(heap, keypos - 1, key, copy_to_table)
}

/// Size one uncompressed ETS tuple element from its start to the next top-level element.
// Port of erts/emulator/beam/erl_db_util.c:db_element_size, OTP-29.1.1.
fn db_element_size(
    object: &StoredTerm,
    element: Term,
    mut following: impl Iterator<Item = Term>,
) -> usize {
    if !element.is_pointer() || element.is_literal() {
        return 0;
    }
    let words = object.words();
    let start = (element.tagged_word() & !7) as usize;
    let end = following
        .find(|next| next.is_pointer() && !next.is_literal())
        .map(|next| (next.tagged_word() & !7) as usize)
        .unwrap_or_else(|| words.as_ptr() as usize + words.len() * 8);
    debug_assert!(end >= start);
    (end - start) / 8
}

fn global_true() -> Atom {
    arinsal_term::atoms::TRUE
}

/// An object already copied into table-owned storage, ready for `Table::insert_prepared`.
pub struct PreparedObject {
    stored: StoredObject,
    hash: u64,
}

/// A copied object in the form of the table type it was made for: `HashDbTerm` or `TreeDbTerm`.
pub(in crate::db) enum StoredObject {
    Hash(HashDbTerm),
    Tree(TreeDbTerm),
}

impl StoredObject {
    /// Copy `term` for a table with these options (`new_dbterm_hash_no_tab`,
    /// `new_dbterm_tree_no_tab`): the table counter is charged when the object is put.
    fn make(
        table_type: TableType,
        compressed: bool,
        keypos: usize,
        term: Term,
    ) -> Result<Self, EtsError> {
        Ok(if table_type == TableType::OrderedSet {
            Self::Tree(StoredTerm::copy_for_table(None, term, compressed, keypos))
        } else {
            Self::Hash(StoredTerm::copy_for_table(None, term, compressed, keypos))
        })
    }

    fn key(&self, keypos: usize) -> Term {
        match self {
            Self::Hash(object) => object.key(keypos),
            Self::Tree(object) => object.key(keypos),
        }
    }

    fn hash_object(self) -> HashDbTerm {
        match self {
            Self::Hash(object) => object,
            Self::Tree(_) => unreachable!("a hash table gets hash objects"),
        }
    }

    fn tree_object(self) -> TreeDbTerm {
        match self {
            Self::Tree(object) => object,
            Self::Hash(_) => unreachable!("a tree table gets tree objects"),
        }
    }
}

pub(crate) struct FixationState {
    pub(crate) time: FixationTime,
    pub(crate) fixing_procs: raw::FixingProcs,
}

// Port of erts/emulator/beam/erl_db_util.h (DbTableCommon.time), OTP-29.1.1.
#[repr(C)]
pub(crate) struct FixationTime {
    pub(crate) monotonic: i64,
    pub(crate) offset: i64,
}

/// Saved list-insert work that helpers may run while holding the table write lock.
// Port of erts/emulator/beam/erl_db.c (ets_insert_2_list_info.continuation_state), OTP-29.1.1.
struct InsertListCtx {
    pending: std::collections::VecDeque<PreparedObject>,
    member_cursor: Option<usize>,
    destroy_copied: bool,
}

/// The magic payload retained by the trapped process and, while busy, the table.
// Port of erts/emulator/beam/erl_db.c (ets_insert_2_list_info), OTP-29.1.1.
pub(crate) struct InsertListInfo {
    pub(crate) list: Term,
    pub(crate) local: Cell<Option<crate::natives::erl_db::ListInsertState>>,
    continuation_state: Cell<Option<InsertListCtx>>,
    pub(crate) return_value: std::sync::atomic::AtomicU64,
}

arinsal_term::magic_payload!(InsertListInfo => ets_insert_2_list_yield_dtor,);

impl InsertListInfo {
    pub(crate) fn new(list: Term) -> Self {
        Self {
            list,
            local: Cell::new(None),
            continuation_state: Cell::new(None),
            return_value: std::sync::atomic::AtomicU64::new(Term::NON_VALUE.tagged_word()),
        }
    }
}

impl DbTable {
    /// Build the table-owned copy of one object, which needs no table state beyond the
    /// creation options: callers do it before taking the table's write lock.
    // Port of erts/emulator/beam/erl_db_hash.c (db_put_hash: the term is copied by
    // `new_dbterm` before the bucket lock is taken for set tables), OTP-29.1.1.
    pub fn prepare_object(
        table_type: TableType,
        compressed: bool,
        keypos: usize,
        object: Term,
    ) -> Result<PreparedObject, EtsError> {
        let key = key_of(object, keypos)?;
        let hash = ets_hash(key);
        let stored = StoredObject::make(table_type, compressed, keypos, object)?;
        Ok(PreparedObject { stored, hash })
    }

    /// Validate an object for this table without copying it into table storage.
    // Port of erts/emulator/beam/erl_db.c (ets_insert_2, ets_insert_new_2), OTP-29.1.1.
    #[inline]
    pub fn check_object(keypos: usize, object: Term) -> Result<(), EtsError> {
        if Tuple::try_from(object).is_ok_and(|tuple| keypos <= tuple.arity()) {
            Ok(())
        } else {
            Err(EtsError::BadArg)
        }
    }
}

impl TableReadGuard<'_> {
    /// Look up the key in an object without copying the object into table storage.
    pub fn member_object(&self, object: Term) -> Result<bool, EtsError> {
        let key = key_of(object, self.keypos())?;
        Ok((self.common().meth.db_member)(self, key))
    }
}

/// Access to the process-global ETS metadata and scheduler table lists.
#[derive(Default)]
pub struct Db;

arinsal_term::magic_payload!(TableReference => db_table_tid_destructor, finalize_table_tid);

/// `{Key, Objects}` for `db_*_lookup`, or `'$end_of_table'` without a key: the objects are the
/// `db_get` result of the key, copied under the same table lock.
// Port of erts/emulator/beam/erl_db_hash.c (db_copy_key_and_objects_hash) and erl_db_tree.c
// (db_copy_key_and_objects_tree), OTP-29.1.1.
fn db_key_and_objects(
    tb: &TableReadGuard<'_>,
    key: Option<Term>,
    ret: &mut ProcessHeapHandle<'_>,
) -> Result<Term, EtsError> {
    let Some(key) = key else {
        return Ok(Term::atom(atoms::EOT));
    };
    let heap = LockedHeap::new(ProcessHeapHandle(&mut *ret.0), None);
    let objects = (tb.common().meth.db_get)(tb, key, heap);
    if objects.is_non_value() {
        return Err(EtsError::BadArg);
    }
    Ok(TermBuilder::new(ret).tuple2(key, objects))
}

/// A table that is completely freed costs what it did before anything was stored in it.
// Port of the ASSERT in erts/emulator/beam/erl_db_hash.c (db_free_table_continue_hash) and
// erl_db_tree.c (db_free_table_continue_tree), OTP-29.1.1; the tree variant also allows one
// `DbFixation` left for a process that exits.
fn debug_assert_table_memory(tb: &TableWriteGuard<'_>, extra: &[usize]) {
    let counters = tb.counters();
    if counters.is_snapshot_ongoing() {
        return;
    }
    let base =
        size_of::<DbTable>() + tb.common().reader_array_size() + counters.nr_of_allocated_bytes();
    let memory = counters.read_approx(MEM_COUNTER_ID);
    debug_assert!(
        extra.iter().any(|extra| memory == (base + extra) as isize),
        "freed table memory {memory} is not {base} (+ one of {extra:?})"
    );
}

/// One ETS table allocation: `DbTableCommon` followed by the `union db_table` member that
/// `common.type` selects (`DbTableHash`/`DbTableTree`/`DbTableCATree`), or `DbTableRelease`
/// after the backend released its allocations.
// Port of erts/emulator/beam/erl_db.h (union db_table) and erl_db_util.h (DbTableCommon),
// OTP-29.1.1.
#[repr(C)]
pub struct DbTable {
    common: DbTableCommon,
    suffix: UnsafeCell<raw::DbTableSuffix>,
}

/// The metadata shared by all ETS table types.
// Port of erts/emulator/beam/erl_db_util.h (DbTableCommon), OTP-29.1.1.
#[repr(C)]
pub struct DbTableCommon {
    /// `DbTable.common.refc`: one for being alive (dropped by `tid_clear`), one for the table's
    /// deletion (dropped when `free_table_continue` finishes), and one for each table list.
    refc: std::sync::atomic::AtomicIsize,
    pub(crate) fix_count: AtomicUsize,
    /// `DbTable.common.all`, changed only by the creating scheduler.
    all: raw::TableListLinks,
    /// `DbTable.common.owned`, changed under the owning process STATUS lock.
    owned: raw::TableListLinks,
    /// `DbTable.common.rwlock`. Single-scheduler nodes leave it uninitialized.
    rwlock: std::mem::MaybeUninit<arinsal_alloc::ethread::ErtsRwMtx>,
    /// `DbTable.common.fixlock`. Single-scheduler nodes leave it uninitialized.
    fixlock: std::mem::MaybeUninit<arinsal_alloc::ethread::ErtsMtx>,
    pub(crate) is_thread_safe: Cell<bool>,
    /// `DbTable.common.type`: the immutable copy of the status at creation.
    r#type: u32,
    owner: OwnerWord,
    heir: Cell<Term>,
    heir_data: Cell<dbterm::HeirData>,
    heir_started_interval: Cell<u64>,
    /// The table's atom, read by its creating scheduler without the table lock.
    the_name: std::sync::atomic::AtomicU64,
    /// `DbTable.common.btid`: released after table storage and locks during `free_dbtable`.
    btid: MagicBin,
    /// `DbTable.common.meth`: the backend operations of `common.type`.
    pub(crate) meth: &'static DbTableMethod,
    /// `DbTable.common.counters`: the item count and the object memory of the table.
    pub(in crate::db) counters: flxctr::FlxCtr,
    /// The fixing process tree and its first-fix time, protected by `fixlock`.
    fixation: UnsafeCell<FixationState>,
    status: StatusWord,
    keypos: i32,
    compress: bool,
    /// Who can look up rows without the table lock (docs/runtime/ets-lock-free-reads.md): the
    /// scheduler of this number, or one of the `LOOKUPS_*` values.
    lookups: AtomicU16,
    /// How often a change began that a lookup may not see a part of: of the protection, of the
    /// name, or one of several objects ([`Self::hide_from_lookups`]).
    access_changes: AtomicU32,
    continuation_ctx: raw::InsertListContinuation,
}

/// `tb->common.status`: written under the table write lock, read without it by lookups.
struct StatusWord(AtomicU32);

impl StatusWord {
    const fn new(status: u32) -> Self {
        Self(AtomicU32::new(status))
    }

    /// The status, under the table lock.
    #[inline(always)]
    fn get(&self) -> u32 {
        self.0.load(AtomicOrdering::Relaxed)
    }

    /// The status without the table lock.
    #[inline(always)]
    fn acquire(&self) -> u32 {
        self.0.load(AtomicOrdering::Acquire)
    }

    #[inline(always)]
    fn set(&self, status: u32) {
        self.0.store(status, AtomicOrdering::Release);
    }
}

/// `tb->common.owner`: written under the table write lock, compared without it by the owner.
struct OwnerWord(AtomicU64);

impl OwnerWord {
    fn new(owner: Term) -> Self {
        Self(AtomicU64::new(owner.tagged_word()))
    }

    #[inline(always)]
    fn get(&self) -> Term {
        raw::load_owner(&self.0)
    }

    fn set(&self, owner: Term) {
        self.0.store(owner.tagged_word(), AtomicOrdering::Release);
    }
}

// Port of erts/emulator/beam/erl_db_util.h (DbTableCommon.refc, DbTable.release), OTP-29.1.1.
const _: () = assert!(std::mem::offset_of!(DbTableCommon, refc) == 0);

impl DbTableCommon {
    /// The table's reference term, built from `tb->common.btid`.
    // Port of erts/emulator/beam/erl_db.c (make_tid), OTP-29.1.1.
    pub fn tid_term<H: HeapAlloc>(&self, dst: &mut H) -> Term {
        TermBuilder::new(dst).magic_ref(self.btid.clone())
    }

    /// Retain `tb->common.btid` while dropping and reacquiring the table lock.
    // Port of erts/emulator/beam/erl_db.c (unfix_table_locked), OTP-29.1.1.
    pub fn tid(&self) -> Tid {
        Tid::from_magic(self.btid.clone())
    }

    /// `tb->common.the_name`.
    pub fn the_name(&self) -> Atom {
        raw::load_name(&self.the_name)
    }

    /// Whether the table holds several objects per key.
    #[inline(always)]
    pub(in crate::db) fn is_bag(&self) -> bool {
        self.r#type & (DB_BAG | DB_DUPLICATE_BAG) != 0
    }

    /// `tb->common.status |= bit` or `&= ~bit`, under the table write lock.
    pub(in crate::db) fn set_status_bit(&self, bit: u32, on: bool) {
        let status = self.status.get();
        self.status
            .set(if on { status | bit } else { status & !bit });
    }
}

impl DbTable {
    /// `tb->common`.
    #[inline(always)]
    pub(crate) fn common(&self) -> &DbTableCommon {
        &self.common
    }

    /// The `DbTable *` a deletion continues on; the deletion's refc keeps it.
    // Port of erts/emulator/beam/erl_db.c (ets_delete_1), OTP-29.1.1.
    pub fn deleting_table(&self) -> DbTablePtr {
        DbTablePtr::from_ref(self)
    }

    /// Continue freeing the backend after `DB_DELETE` revokes access to the table.
    // Port of erts/emulator/beam/erl_db.c (free_table_continue), OTP-29.1.1.
    pub(crate) fn db_free_table_continue(&self, reds: &mut isize) {
        self.with_exclusive_access(|table| {
            (self.common().meth.db_free_table_continue)(table, reds)
        });
    }

    /// Drop the deletion's reference once `free_table_continue` has finished.
    // Port of erts/emulator/beam/erl_db.c (free_table_continue: table_dec_refc), OTP-29.1.1.
    pub fn table_dec_refc(&self) {
        raw::table_dec_refc(self, 0);
    }

    /// Retain `DbTable.common.btid` for a list insert that can yield before locking the table.
    // Port of erts/emulator/beam/erl_db.c (ets_insert_2_list_driver), OTP-29.1.1.
    pub fn tid(&self) -> Tid {
        Tid::from_magic(self.common().btid.clone())
    }

    /// Clear the indirection and drop the "alive" reference, returning the scheduler whose
    /// list still holds the table only on the first unlink.
    // Port of erts/emulator/beam/erl_db.c (tid_clear, delete_sched_table), OTP-29.1.1.
    pub fn tid_clear(&self) -> Option<(usize, DbTablePtr)> {
        let reference = self
            .common()
            .btid
            .downcast_ref::<TableReference>()
            .expect("ETS tid indirection");
        reference.table.clear(self).then(|| {
            raw::table_dec_refc(self, 1);
            (
                arinsal_erts_process::unique::ref_numbers_thr_id(self.common().btid.id()),
                DbTablePtr::from_ref(self),
            )
        })
    }

    /// Whether `DbTable.common.type` specifies a named table.
    pub fn is_named(&self) -> bool {
        self.common().r#type & DB_NAMED_TABLE != 0
    }

    /// Whether table record operations take the table read lock and finer write locks.
    pub fn is_fine_locked(&self) -> bool {
        self.common().r#type & DB_FINE_LOCKED != 0
    }

    /// The ETS table type recorded at creation.
    pub fn table_type(&self) -> TableType {
        match self.common().r#type
            & (DB_SET | DB_BAG | DB_DUPLICATE_BAG | DB_ORDERED_SET | DB_CA_ORDERED_SET)
        {
            DB_SET => TableType::Set,
            DB_BAG => TableType::Bag,
            DB_DUPLICATE_BAG => TableType::DuplicateBag,
            DB_ORDERED_SET | DB_CA_ORDERED_SET => TableType::OrderedSet,
            _ => unreachable!("ets_new_2 sets one table type"),
        }
    }

    /// The immutable key position used by `ets_insert_2_list` before taking the table lock.
    pub fn keypos(&self) -> usize {
        self.common().keypos as usize
    }

    /// The immutable compression flag used when copying ETS objects.
    pub fn is_compressed(&self) -> bool {
        self.common().compress
    }

    /// Offset of the stored tuple inside the backend's `DbTerm` node (`tb->common.type`).
    // Port of erts/emulator/beam/erl_db_util.h (DbTerm placement in HashDbTerm/TreeDbTerm),
    // OTP-29.1.1.
    #[inline]
    pub(in crate::db) fn dbterm_offset(&self) -> usize {
        if self.common().r#type & (DB_ORDERED_SET | DB_CA_ORDERED_SET) != 0 {
            TREE_DBTERM_OFFSET
        } else {
            HASH_DBTERM_OFFSET
        }
    }

    /// Current name of the table, also available to the scheduler table listing.
    pub fn name(&self) -> Atom {
        self.common().the_name()
    }

    /// Publish the new name under the table write lock and both name-bucket locks.
    /// Returns `None` when a concurrent rename changed the old name of a table identified by tid.
    // Port of erts/emulator/beam/erl_db.c (ets_rename_2), OTP-29.1.1.
    pub fn rename_locked(
        &self,
        _table: &TableWriteGuard<'_>,
        old_name: Option<Atom>,
        new_name: Atom,
        _name_locks: &raw::RenameNameLocks,
    ) -> Result<Option<bool>, EtsError> {
        let named = self.is_named();
        if named {
            if old_name != Some(self.name()) {
                return Ok(None);
            }
            if !raw::insert_named_tab(new_name, self, true) {
                return Err(EtsError::NameTaken);
            }
            assert!(raw::remove_named_tab(old_name.expect("named table")));
        }
        self.common()
            .the_name
            .store(Term::atom(new_name).tagged_word(), AtomicOrdering::Relaxed);
        self.common().access_changed();
        Ok(Some(named))
    }

    /// The common part of a new table and the `number_of_locks` its `db_create` reads.
    // Port of erts/emulator/beam/erl_db.c (ets_new_2), OTP-29.1.1.
    fn ets_new_common(creation: TableOptions, btid: MagicBin) -> (DbTableCommon, usize) {
        let status = creation.status_bits();
        // Port of erts/emulator/beam/erl_db.c (ets_new_2: erts_flxctr_init with
        // `status & DB_FINE_LOCKED && is_decentralized_counters`), OTP-29.1.1.
        let counters = flxctr::FlxCtr::new(
            creation.decentralized_counters
                && creation.write_concurrency != WriteConcurrency::Disabled,
        );
        // `set_heir` sets `heir` (and, for a pid, the rest) on the allocated table.
        let heir_data =
            dbterm::HeirData::new(&counters, Term::atom(arinsal_term::atoms::UNDEFINED));
        let common = DbTableCommon {
            // Port of erts/emulator/beam/erl_db.c (make_btid: erts_refc_init(&refc, 2)).
            refc: std::sync::atomic::AtomicIsize::new(2),
            fix_count: AtomicUsize::new(0),
            all: raw::TableListLinks::new(),
            owned: raw::TableListLinks::new(),
            rwlock: raw::db_init_rwlock(status & (DB_FINE_LOCKED | DB_FREQ_READ) != 0),
            fixlock: raw::db_init_fixlock(),
            is_thread_safe: Cell::new(status & DB_FINE_LOCKED == 0),
            r#type: status,
            owner: OwnerWord::new(creation.owner),
            heir: Cell::new(Term::atom(arinsal_term::atoms::NONE)),
            heir_data: Cell::new(heir_data),
            heir_started_interval: Cell::new(0),
            the_name: std::sync::atomic::AtomicU64::new(Term::atom(creation.name).tagged_word()),
            btid,
            meth: if status & DB_ORDERED_SET != 0 {
                &DB_TREE
            } else if status & DB_CA_ORDERED_SET != 0 {
                &DB_CATREE
            } else {
                &DB_HASH
            },
            counters,
            fixation: UnsafeCell::new(FixationState {
                time: FixationTime {
                    monotonic: 0,
                    offset: 0,
                },
                fixing_procs: raw::FixingProcs::new(),
            }),
            status: StatusWord::new(status),
            keypos: creation.keypos as i32,
            compress: creation.compressed,
            lookups: AtomicU16::new(
                if creation.compressed || status & (DB_ORDERED_SET | DB_CA_ORDERED_SET) != 0 {
                    LOOKUPS_LOCKED
                } else if status & DB_PRIVATE != 0 {
                    LOOKUPS_OWNER
                } else {
                    LOOKUPS_NONE
                },
            ),
            access_changes: AtomicU32::new(0),
            continuation_ctx: raw::InsertListContinuation::new(),
        };
        // Port of erts/emulator/beam/erl_db.c (db_init_lock), OTP-29.1.1.
        erts_db_alc_mem_update(&common.counters, 0, common.reader_array_size());
        // Port of erts/emulator/beam/erl_db.c (ets_new_2): the counter starts with `sizeof(DbTable)`
        // (`erts_db_alloc(ERTS_ALC_T_DB_TABLE, &init_tb, sizeof(DbTable))`) and the allocation of the
        // decentralized counter array (`erts_flxctr_nr_of_allocated_bytes`).
        erts_db_alc_mem_update(
            &common.counters,
            0,
            size_of::<DbTable>() + common.counters.nr_of_allocated_bytes(),
        );
        let number_of_locks = match creation.write_concurrency {
            WriteConcurrency::Fixed(count) => count,
            _ => 0,
        };
        (common, number_of_locks)
    }

    /// Service a pending auto hash lock-array adjustment before acquiring a BIF's table lock.
    // Port of erts/emulator/beam/erl_db_hash.h (DB_HASH_ADAPT_NUMBER_OF_LOCKS) and
    // erl_db_hash.c (db_hash_adapt_number_of_locks), OTP-29.1.1.
    #[inline]
    pub fn adapt_hash_locks(&self) {
        if self.hash_resize_state().is_some_and(|state| {
            state.load(AtomicOrdering::Relaxed) != raw::hash_table::RESIZE_NORMAL
        }) {
            self.adapt_number_of_locks();
        }
    }

    #[cold]
    fn adapt_number_of_locks(&self) {
        let mut table = self.write();
        // A lookup can have obtained the table before tid_clear. Only the common prefix
        // is live after deletion, even though thread progress still protects the allocation.
        if table.is_detached() {
            return;
        }
        let fixed = table.is_fixed();
        let hash = table.hash_mut();
        let resize_state = self.hash_resize_state().expect("auto hash table");
        let old = hash.adapt_number_of_locks(
            &self.common().counters,
            resize_state,
            fixed,
            self.common().r#type & DB_FREQ_READ != 0,
        );
        drop(table);
        if let Some(old) = old {
            // `erts_db_free` of the old lock array after the table lock is released.
            old.free(&self.common().counters);
        }
    }
}

/// `erts_debug:set_internal_state(ets_force_split, {Tid, On})`; false unless a CA tree.
// Port of erts/emulator/beam/erl_db.c (erts_ets_force_split), OTP-29.1.1.
pub fn erts_ets_force_split(tb: &DbTable, on: bool) -> bool {
    if tb.common().r#type & DB_CA_ORDERED_SET == 0 {
        return false;
    }
    let table = tb.write();
    if !table.is_detached() {
        table.catree().force_split(table.common(), on);
    }
    table.unlock();
    true
}

/// `erts_debug:set_internal_state(ets_debug_random_split_join, {Tid, On})`.
// Port of erts/emulator/beam/erl_db.c (erts_ets_debug_random_split_join) and erl_db_catree.c
// (db_catree_debug_random_split_join), OTP-29.1.1.
pub fn erts_ets_debug_random_split_join(tb: &DbTable, on: bool) -> bool {
    if tb.common().r#type & DB_CA_ORDERED_SET == 0 {
        return false;
    }
    let table = tb.write();
    if !table.is_detached() {
        table
            .common()
            .set_status_bit(DB_CATREE_DEBUG_RANDOM_SPLIT_JOIN, on);
    }
    table.unlock();
    true
}

impl Drop for DbTableCommon {
    fn drop(&mut self) {
        // Port of erts/emulator/beam/erl_db.c (free_dbtable), OTP-29.1.1.
        erts_db_alc_mem_update(&self.counters, self.counters.nr_of_allocated_bytes(), 0);
        erts_db_alc_mem_update(&self.counters, self.reader_array_size(), 0);
        self.destroy_rwlock();
        self.destroy_fixlock();
        debug_assert!(
            self.counters.is_snapshot_ongoing()
                || self.counters.read_approx(MEM_COUNTER_ID) == size_of::<DbTable>() as isize
        );
        // Port of erts/emulator/beam/erl_db.c::free_dbtable: `btid` is released only after
        // `tid_clear` nulled its non-owning table pointer and the table lock/storage are done.
        assert!(
            self.btid
                .downcast_ref::<TableReference>()
                .is_some_and(|reference| reference.table.is_null())
        );
        debug_assert_eq!(self.refc.load(AtomicOrdering::Relaxed), 0);
    }
}

impl Db {
    /// Start the emulator's registry; `meta_name_tab` must already be set up by [`init_db`].
    pub const fn new() -> Self {
        Self
    }
}

#[cfg(test)]
mod lookup_state_tests;

mod busy;
mod guard_state;
mod lockless;
mod owned_tables;
#[cfg(test)]
mod stored_size_tests;
mod stored_term;
mod table_info;
mod table_method;
mod table_ref;
mod update_handle;
