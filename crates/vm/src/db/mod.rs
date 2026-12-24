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
use flxctr::FlxCtr;
use tree::{Node, TreeRoot};
pub use tree_select::{
    SavedKey, ScanPosition, TREE_SELECT_ITERATIONS, TreeModifyEnd, TreeScanEnd, past_end_condition,
};

use crate::erl_time_sup;
use crate::proc_create::raw::{ERTS_PSD_ETS_OWNED_TABLES, erts_psd_get_word, erts_psd_set_word};
use arinsal_arith::{ArithError, big};
use arinsal_term::raw::Tuple;
use arinsal_term::{
    Atom, HeapAlloc, HeapFactory, HeapReservation, MagicBin, ProcessHeapHandle, Term, TermBuilder,
    TermError, VecHeap, atoms, cmp, copy_term, exact_eq, global_atoms,
};
use raw::update_counter_record;
use std::cell::{Cell, UnsafeCell};
use std::ptr::NonNull;
use std::sync::atomic::{AtomicU16, AtomicU32, AtomicU64, AtomicUsize, Ordering as AtomicOrdering};

use hash::{HashStorage, ets_hash};

/// A strong handle to a table's magic binary, which is the table identity in erts.
#[derive(Clone)]
pub struct Tid(SharedTable);

impl std::fmt::Debug for Tid {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("Tid").field(&self.0.0.id()).finish()
    }
}

impl PartialEq for Tid {
    fn eq(&self, other: &Self) -> bool {
        SharedTable::ptr_eq(&self.0, &other.0)
    }
}

impl Eq for Tid {}

impl std::hash::Hash for Tid {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        std::hash::Hash::hash(&self.0.0.id(), state);
    }
}

impl Tid {
    pub(crate) fn from_magic(magic: MagicBin) -> Self {
        Self(SharedTable::from_magic(magic))
    }

    /// The live `DbTable *` exposed through this tid, or NULL after `tid_clear`.
    pub fn address(&self) -> usize {
        self.0.table_address()
    }

    /// Build the table's magic reference on the process heap (`make_tid`).
    pub fn to_term<H: HeapAlloc>(&self, heap: &mut H) -> Term {
        self.0.to_term(heap)
    }

    /// Decode a live table handle through its magic binary's nullable table pointer.
    // Port of erts/emulator/beam/erl_db.c (`tid2tab`, `btid2tab`), OTP-29.1.1.
    pub fn from_term(term: Term) -> Option<Self> {
        let magic = term.magic_bin()?;
        magic.downcast_ref::<TableReference>()?;
        Some(Self(SharedTable::from_magic(magic)))
    }

    /// The table pointer of a live tid, without retaining its magic binary or the table.
    // Port of erts/emulator/beam/erl_db.c (tid2tab, btid2tab), OTP-29.1.1.
    #[inline]
    pub fn term_table(term: Term) -> Result<DbTablePtr, EtsError> {
        term.with_magic_payload::<TableReference, _>(|reference| {
            reference
                .table
                .pointer()
                .map(DbTablePtr)
                .ok_or(EtsError::NoTable)
        })
        .unwrap_or(Err(EtsError::BadArgCause(arinsal_term::atoms::TYPE)))
    }

    /// Whether a magic reference has the table tid destructor, including after deletion.
    // Port of erts/emulator/beam/erl_db.c (`tid2tab` destructor check), OTP-29.1.1.
    pub fn is_reference(term: Term) -> bool {
        term.with_magic_payload::<TableReference, _>(|_| ())
            .is_some()
    }

    /// Resolve a retained magic binary's live table pointer (`btid2tab`).
    pub fn table_pointer(&self) -> Option<DbTablePtr> {
        self.0.table_pointer().map(DbTablePtr)
    }
}

/// A `DbTable *`. It counts no reference of its own: the table stays allocated while a
/// holder keeps it, either a `common.refc` reference (the creator, the owner list
/// `ERTS_PSD_ETS_OWNED_TABLES`, a deletion in progress, a scheduled list removal) or the BIF
/// that resolved it with `tid2tab`/`btid2tab`/the name table, until its scheduler reports
/// thread progress.
// Port of erts/emulator/beam/erl_db.c (`DbTable *tb` of the BIFs, `save_owned_table`,
// `delete_owned_table`), OTP-29.1.1.
#[derive(Clone, Copy)]
pub struct DbTablePtr(NonNull<DbTable>);

impl DbTablePtr {
    /// The direct table pointer stored in `ERTS_PSD_ETS_OWNED_TABLES`.
    // Port of erts/emulator/beam/erl_db.c (`erts_db_process_exiting`), OTP-29.1.1.
    pub fn address(&self) -> usize {
        self.0.as_ptr() as usize
    }

    /// The table's magic identity (`tb->common.btid`).
    // Port of erts/emulator/beam/erl_db.c (`GET_OWNED_TABLE`, `tid2tab`), OTP-29.1.1.
    pub fn tid(&self) -> Tid {
        self.table().tid()
    }
}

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

impl StoredTerm {
    /// `db_store_term` of a new term: charged to `counters` as `erts_db_alloc(DB_TERM, tb, ..)`,
    /// or not at all (`tb == NULL`) when the caller adds the size at the put.
    fn copy_for_table<P: Prefix>(
        counters: Option<&FlxCtr>,
        term: Term,
        compressed: bool,
        keypos: usize,
    ) -> DbTerm<P> {
        let mut fresh = None;
        Self::store_term(counters, None, &mut fresh, term, compressed, keypos);
        fresh.expect("new DbTerm")
    }

    /// `db_store_term(tb, old, ..)`: the old block is reallocated in place and the table counter
    /// follows by `erts_db_realloc`.
    fn replace_from_input<P: Prefix>(
        counters: &FlxCtr,
        old: &mut DbTerm<P>,
        term: Term,
        compressed: bool,
        keypos: usize,
    ) {
        Self::store_term(
            Some(counters),
            Some(old),
            &mut None,
            term,
            compressed,
            keypos,
        )
    }

    // Port of erts/emulator/beam/erl_db_util.c (db_store_term, db_store_term_comp), OTP-29.1.1.
    fn store_term<P: Prefix>(
        counters: Option<&FlxCtr>,
        old: Option<&mut DbTerm<P>>,
        fresh: &mut Option<DbTerm<P>>,
        term: Term,
        compressed: bool,
        keypos: usize,
    ) {
        if compressed {
            let expanded_words = arinsal_term::size_object(term);
            dbterm::store_term_comp(old, fresh, term, keypos, expanded_words, counters);
        } else {
            dbterm::store_term(old, fresh, term, counters);
        }
    }

    // Port of erts/emulator/beam/erl_db_util.c (db_eq_comp), OTP-29.1.1.
    pub(in crate::db) fn exact_eq_input(&self, other: Term, keypos: usize, offset: usize) -> bool {
        if !self.is_compressed() {
            return exact_eq(self.term(), other);
        }
        let temporary = dbterm::TmpDbTerm::new(self, keypos, offset).expect("live compressed row");
        exact_eq(temporary.dbterm().term(), other)
    }

    fn exact_eq_stored(&self, other: &StoredTerm, keypos: usize, offset: usize) -> bool {
        if !other.is_compressed() {
            return self.exact_eq_input(other.term(), keypos, offset);
        }
        let temporary = dbterm::TmpDbTerm::new(other, keypos, offset).expect("live compressed row");
        self.exact_eq_input(temporary.dbterm().term(), keypos, offset)
    }

    fn arity(&self) -> usize {
        arinsal_term::erl_term::tuple_arity(self.term()).unwrap_or(0)
    }

    fn tuple_element(&self, index: usize) -> Option<Term> {
        Tuple::try_from(self.term()).ok()?.get(index)
    }

    // Port of erts/emulator/beam/erl_db_util.c (db_copy_element_from_ets), OTP-29.1.1.
    pub(in crate::db) fn copy_element_out(
        &self,
        index: usize,
        offset: usize,
        dst: &mut ProcessHeapHandle<'_>,
    ) -> Result<Term, EtsError> {
        let tuple =
            arinsal_term::raw::Tuple::try_from(self.term()).map_err(|_| EtsError::BadArg)?;
        let element = tuple.get(index).ok_or(EtsError::BadArg)?;
        if self.is_compressed() {
            if self.is_encoded_element(index) {
                // `erts_factory_proc_prealloc_init(&factory, p, sz)`, `erts_decode_ext_ets` and
                // `erts_factory_close` (`extra` is 0 here).
                let size = self.decoded_element_words(index, offset)?;
                let mut factory = HeapFactory::proc_prealloc_init(dst.0, size);
                let copy = self.decode_element(index, offset, &mut factory);
                factory.erts_factory_close();
                return copy;
            }
            return Ok(copy_term(element, dst));
        }
        if !element.is_pointer() || element.is_literal() {
            return Ok(element);
        }
        let words = self.words();
        let start = ((element.tagged_word() & !7) as usize - words.as_ptr() as usize) / 8;
        let size = db_element_size(self, element, tuple.elements().skip(index + 1));
        Ok(arinsal_term::copy_shallow(
            element,
            &words[start..][..size],
            dst,
        ))
    }

    /// `HAlloc(p, size)` followed by `db_copy_object_from_ets` on the block.
    // Port of erts/emulator/beam/erl_db_util.h (db_copy_object_from_ets), OTP-29.1.1.
    fn copy_out<H: arinsal_term::HeapWithOffHeap>(
        &self,
        keypos: usize,
        offset: usize,
        dst: &mut H,
    ) -> Result<Term, EtsError> {
        let hp = dst.alloc_halloc(self.alloc_words());
        self.db_copy_object_from_ets(keypos, offset, hp, dst)
            .0
            .map_err(|_| EtsError::BadArg)
    }

    pub(in crate::db) fn refc_binaries<H: HeapAlloc>(&self, dst: &mut H) -> Vec<Term> {
        // Port of erts/emulator/beam/erl_bif_info.c (`erts_bld_bin_list`),
        // OTP-29.1.1: report each BinRef from this DbTerm's first_oh chain.
        let mut terms = Vec::new();
        self.for_each_binary(|address, size, refc| {
            let mut builder = TermBuilder::new(dst);
            let address = builder.int_from_i128(address as i128);
            let size = builder.int_from_i128(size as i128);
            let refc = builder.int_from_i128(refc as i128);
            terms.push(builder.tuple3(address, size, refc));
        });
        terms
    }

    /// Run a match operation while a compressed row's decoded tuple is resident in `temp_alloc`.
    // Port of `db_alloc_tmp_uncompressed` / `db_free_tmp_uncompressed` in erl_db_util.c,
    // OTP-29.1.1: keep the independent temporary tuple and its off-heap chain alive through
    // matching, then release both before advancing to the next row.
    fn with_term_for_filter<R>(
        &self,
        keypos: usize,
        offset: usize,
        run: impl FnOnce(Term) -> Result<R, EtsError>,
    ) -> Result<R, EtsError> {
        if !self.is_compressed() {
            return run(self.term());
        }
        let temporary = dbterm::TmpDbTerm::new(self, keypos, offset)?;
        run(temporary.dbterm().term())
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

// Port of erts/emulator/beam/erl_db.c (do_update_element) and erl_db_util.c
// (db_do_update_element), OTP-29.1.1.
fn update_element_record(
    (object, handle): (&mut StoredTerm, &mut DbUpdateTerm),
    updates: Term,
    tb: &DbTable,
) -> Result<(), EtsError> {
    use arinsal_term::raw::{Cons, Tuple};

    let mut cell = [0; 2];
    let updates = if Tuple::try_from(updates).is_ok() {
        arinsal_term::raw::Uninit::from(&mut cell[..]).cons_at(updates, Term::NIL)
    } else {
        updates
    };
    let arity = object.arity();
    let mut iter = updates;
    while iter != Term::NIL {
        let cons = Cons::list_val(iter).ok_or(EtsError::BadArg)?;
        let entry = Tuple::try_from(cons.head()).map_err(|_| EtsError::BadArg)?;
        if entry.arity() != 2 {
            return Err(EtsError::BadArg);
        }
        let position = entry
            .get(0)
            .and_then(Term::as_small)
            .ok_or(EtsError::BadArg)?;
        if position as usize == tb.keypos() {
            return Err(EtsError::BadArgCause(arinsal_term::atoms::KEYPOS));
        }
        if position < 1 || position as usize > arity {
            return Err(EtsError::BadArgCause(arinsal_term::atoms::POSITION));
        }
        iter = cons.tail();
    }
    let mut iter = updates;
    while iter != Term::NIL {
        let cons = Cons::list_val(iter).expect("validated operation list");
        let entry = Tuple::try_from(cons.head()).expect("validated operation tuple");
        let position = entry
            .get(0)
            .and_then(Term::as_small)
            .expect("validated position");
        handle.update_element(object, tb, position as usize, entry.get(1).unwrap())?;
        iter = cons.tail();
    }
    Ok(())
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

impl TableReadGuard<'_> {
    fn fixed_count(&self) -> usize {
        self.common().fix_count.load(AtomicOrdering::Acquire)
    }

    pub(crate) fn is_fixed(&self) -> bool {
        self.fixed_count() != 0
    }

    /// Whether `ets_delete_1` has set `DB_DELETE` for this table.
    // Port of erts/emulator/beam/erl_db.c (`db_get_table_aux`, `handle_lacking_permission`), OTP-29.1.1.
    pub fn is_detached(&self) -> bool {
        self.common().status.get() & DB_DELETE != 0
    }

    /// `tb->common.status & what` of `db_get_table_aux`, before inspecting the caller or the
    /// transition state.
    // Port of erts/emulator/beam/erl_db.c (db_get_table_aux), OTP-29.1.1.
    #[inline]
    pub fn permits_access(&self, what: u32) -> bool {
        self.common().status.get() & what != 0
    }

    /// The owner, read under the table lock.
    pub fn owner(&self) -> Term {
        self.common().owner.get()
    }

    /// `tb->common.heir`: an internal pid or `none`, read under the table lock.
    pub fn heir(&self) -> Term {
        self.common().heir.get()
    }

    /// `tb->common.heir_started_interval`: the heir's `started_interval` stored by `set_heir`.
    pub fn heir_started_interval(&self) -> u64 {
        self.common().heir_started_interval.get()
    }

    /// `tb->common.heir_data`, unwrapped from its one-tuple `DbTerm` when boxed, as
    /// `give_away_to_heir` reads it; `THE_NON_VALUE` for `{heir, Pid}`.
    // Port of erts/emulator/beam/erl_db.c (give_away_to_heir), OTP-29.1.1.
    pub fn heir_data_term(&self) -> Term {
        self.heir_data().term()
    }

    /// The table's current protection, read under the table lock.
    pub fn protection(&self) -> Protection {
        match self.common().status.get() & DB_PROTECTION {
            DB_PRIVATE => Protection::Private,
            DB_PROTECTED => Protection::Protected,
            DB_PUBLIC => Protection::Public,
            _ => unreachable!("table protection requires an accessible table"),
        }
    }

    /// The creation flag for frequent readers.
    pub fn read_concurrency(&self) -> bool {
        self.common().r#type & DB_FREQ_READ != 0
    }

    /// The creation flags for concurrent writes.
    pub fn write_concurrency(&self) -> WriteConcurrency {
        match self.common().r#type
            & (DB_FINE_LOCKED | DB_FINE_LOCKED_AUTO | DB_EXPLICIT_LOCK_GRANULARITY)
        {
            DB_FINE_LOCKED => WriteConcurrency::Enabled,
            bits if bits == DB_FINE_LOCKED | DB_FINE_LOCKED_AUTO => WriteConcurrency::Auto,
            bits if bits == DB_FINE_LOCKED | DB_EXPLICIT_LOCK_GRANULARITY => {
                WriteConcurrency::Fixed(self.hash().lock_count())
            }
            _ => WriteConcurrency::Disabled,
        }
    }

    /// The table type, which is immutable after creation.
    #[inline]
    pub fn table_type(&self) -> TableType {
        self.db_table().table_type()
    }

    /// `tb->common.status & (DB_SET | DB_ORDERED_SET | DB_CA_ORDERED_SET)`: at most one object
    /// per key, as `do_update_counter` and `do_update_element` require.
    #[inline(always)]
    pub fn is_set_status(&self) -> bool {
        self.common().r#type & (DB_SET | DB_ORDERED_SET | DB_CA_ORDERED_SET) != 0
    }

    /// The one-based, immutable key position.
    #[inline]
    pub fn keypos(&self) -> usize {
        self.db_table().keypos()
    }

    /// The table's `common.counters` (`DbTable.common.counters`).
    pub fn counters(&self) -> &flxctr::FlxCtr {
        &self.common().counters
    }

    /// `ets:info(T, memory)`: the table's byte counter in words.
    // Port of erts/emulator/beam/erl_db.c (table_info: am_memory), OTP-29.1.1.
    pub fn memory_words(&self) -> usize {
        memory_words_of(self.counters().read_approx(MEM_COUNTER_ID)).max(0) as usize
    }

    /// Return one `ets:info/2` value.
    pub fn info_item<H: HeapAlloc>(
        &self,
        common: &DbTableCommon,
        key: Atom,
        dst: &mut H,
    ) -> Result<Term, EtsError> {
        self.info_item_with_counters(common, key, dst, None)
    }

    /// `table_info` of `erl_db.c`, with `size` and `memory` taken from a counter snapshot
    /// (`ets_info_1/2` read them from `erts_flxctr_snapshot`, not from the table).
    pub fn info_item_with_counters<H: HeapAlloc>(
        &self,
        common: &DbTableCommon,
        key: Atom,
        dst: &mut H,
        counters: Option<CounterValues>,
    ) -> Result<Term, EtsError> {
        use arinsal_term::atoms;
        let bool_term = |value: bool| Term::atom(if value { atoms::TRUE } else { atoms::FALSE });
        let int_term = |value: usize, dst: &mut H| -> Result<Term, EtsError> {
            // Port of erts/emulator/beam/big.c (erts_make_integer), OTP-29.1.1.
            if let Ok(value) = i64::try_from(value)
                && let Some(term) = Term::small(value)
            {
                return Ok(term);
            }
            Ok(TermBuilder::new(dst).int_from_i128(value as i128))
        };
        match key {
            atoms::ID => Ok(common.tid_term(dst)),
            atoms::NAME => Ok(Term::atom(common.the_name())),
            atoms::TYPE => Ok(Term::atom(match self.table_type() {
                TableType::Set => atoms::SET,
                TableType::OrderedSet => atoms::ORDERED_SET,
                TableType::Bag => atoms::BAG,
                TableType::DuplicateBag => atoms::DUPLICATE_BAG,
            })),
            atoms::KEYPOS => Ok(Term::make_small(i64::from(common.keypos))),
            atoms::PROTECTION => Ok(Term::atom(match self.protection() {
                Protection::Private => atoms::PRIVATE,
                Protection::Protected => atoms::PROTECTED,
                Protection::Public => atoms::PUBLIC,
            })),
            atoms::OWNER => Ok(self.owner()),
            // Port of erts/emulator/beam/erl_db.c (table_info), OTP-29.1.1.
            atoms::HEIR => Ok(self.heir()),
            atoms::SIZE => match counters {
                Some(counters) => int_term(counters.size as usize, dst),
                // `(Uint) DB_GET_APPROX_NITEMS(tb)`: a hash counter pushed below zero by
                // pseudo-deleted siblings (db_take_hash) wraps.
                None => int_term(self.counters().read_approx(NITEMS_COUNTER_ID) as usize, dst),
            },
            atoms::MEMORY => match counters {
                Some(counters) => {
                    int_term(memory_words_of(counters.memory_bytes).max(0) as usize, dst)
                }
                None => int_term(self.memory_words(), dst),
            },
            // Port of erts/emulator/beam/erl_db.c (table_info: `ret = erts_this_dist_entry->sysname`).
            atoms::NODE => Ok(Term::atom(arinsal_term::this_node().0)),
            atoms::NAMED_TABLE => Ok(bool_term(self.db_table().is_named())),
            atoms::READ_CONCURRENCY => Ok(bool_term(self.read_concurrency())),
            atoms::WRITE_CONCURRENCY if self.protection() == Protection::Private => {
                Ok(Term::atom(atoms::FALSE))
            }
            atoms::WRITE_CONCURRENCY => Ok(match self.write_concurrency() {
                WriteConcurrency::Disabled => Term::atom(atoms::FALSE),
                WriteConcurrency::Enabled => Term::atom(atoms::TRUE),
                WriteConcurrency::Auto => Term::atom(atoms::AUTO),
                WriteConcurrency::Fixed(count) => {
                    let count = int_term(count, dst)?;
                    TermBuilder::new(dst)
                        .tuple2(Term::atom(atoms::DEBUG_HASH_FIXED_NUMBER_OF_LOCKS), count)
                }
            }),
            atoms::DECENTRALIZED_COUNTERS => Ok(bool_term(self.counters().is_decentralized())),
            atoms::COMPRESSED => Ok(bool_term(self.db_table().is_compressed())),
            // For debugging purposes: print_table(ERTS_PRINT_STDOUT, NULL, true, tb).
            atoms::DATA => {
                let mut out = Vec::new();
                self.print_table(common, &mut out, true);
                crate::erl_printf::erts_print_stdout(&out);
                Ok(Term::atom(atoms::TRUE))
            }
            // `ERTS_IS_ATOM_STR("fixed", What)` and friends: erts has no `am_*` for the
            // debug items and compares the atom text.
            _ => match global_atoms().text(key) {
                "fixed" => Ok(bool_term(self.is_fixed())),
                "safe_fixed" => Ok(self.fixation_info(common, false, dst)),
                "safe_fixed_monotonic_time" => Ok(self.fixation_info(common, true, dst)),
                "stats" => self.stats_term(dst),
                _ => Err(EtsError::BadArg),
            },
        }
    }

    // Port of erts/emulator/beam/erl_db.c (table_info, fixing_procs_info_op), OTP-29.1.1.
    fn fixation_info<H: HeapAlloc>(
        &self,
        common: &DbTableCommon,
        monotonic: bool,
        dst: &mut H,
    ) -> Term {
        let state = common.lock_fixation();
        if !self.is_fixed() {
            return Term::atom(arinsal_term::atoms::FALSE);
        }
        let mut processes = Term::NIL;
        state.fixing_procs.foreach(|pid, count| {
            let (entry, cell) = dst.halloc_with_extra(5, 100).split_at(3);
            let entry = entry.tuple2_at(pid, Term::make_small(count as i64));
            processes = cell.cons_at(entry, processes);
        });

        let (hp, time) = if monotonic {
            let time = state.time.monotonic + erl_time_sup::ERTS_MONOTONIC_OFFSET_NATIVE;
            if let Some(small) = Term::small(time) {
                (dst.halloc(3), small)
            } else {
                let (integer, hp) = dst.halloc(5).split_at(2);
                let digits = [time.unsigned_abs()];
                let big = if time < 0 {
                    integer.neg_bignum_prefix_at(1, digits)
                } else {
                    integer.pos_bignum_prefix_at(1, digits)
                };
                (hp, big)
            }
        } else {
            // Port of erts/emulator/beam/erl_time_sup.c (make_timestamp_value), OTP-29.1.1.
            let micros = (state.time.monotonic + state.time.offset) / 1_000;
            let seconds = micros / 1_000_000;
            let mega = micros / 1_000_000_000_000;
            let (timestamp, hp) = dst.halloc(7).split_at(4);
            let timestamp = timestamp.tuple3_at(
                Term::make_small(mega),
                Term::make_small(seconds - mega * 1_000_000),
                Term::make_small(micros - seconds * 1_000_000),
            );
            (hp, timestamp)
        };
        hp.tuple2_at(time, processes)
    }

    /// The `ets:info/1` property list with `size` and `memory` from a counter snapshot.
    pub fn info_list_with_counters<H: HeapAlloc>(
        &self,
        common: &DbTableCommon,
        dst: &mut H,
        counters: Option<CounterValues>,
    ) -> Result<Term, EtsError> {
        use arinsal_term::atoms;
        let names = [
            atoms::ID,
            atoms::DECENTRALIZED_COUNTERS,
            atoms::READ_CONCURRENCY,
            atoms::WRITE_CONCURRENCY,
            atoms::COMPRESSED,
            atoms::MEMORY,
            atoms::OWNER,
            atoms::HEIR,
            atoms::NAME,
            atoms::SIZE,
            atoms::NODE,
            atoms::NAMED_TABLE,
            atoms::TYPE,
            atoms::KEYPOS,
            atoms::PROTECTION,
        ];
        let mut items = Vec::with_capacity(names.len());
        for name in names {
            let value = self.info_item_with_counters(common, name, dst, counters)?;
            items.push(TermBuilder::new(dst).tuple2(Term::atom(name), value));
        }
        Ok(TermBuilder::new(dst).list_from_iter(items))
    }

    fn stats_term<H: HeapAlloc>(&self, dst: &mut H) -> Result<Term, EtsError> {
        let tb = self.db_table();
        if tb.is_tree_table() {
            Ok(Term::atom(arinsal_term::atoms::FALSE))
        } else if tb.is_catree_table() {
            {
                let (bases, depth) = self.catree().stats();
                let routes = Term::small((bases - 1) as i64).ok_or(EtsError::BadArg)?;
                let bases = Term::small(bases as i64).ok_or(EtsError::BadArg)?;
                let depth = Term::small(depth as i64).ok_or(EtsError::BadArg)?;
                Ok(TermBuilder::new(dst).tuple3(routes, bases, depth))
            }
        } else {
            {
                let storage = self.hash();
                let stats = storage.db_calc_stats_hash();
                let mut builder = TermBuilder::new(dst);
                let avg = builder.float(f64::from(stats.avg_chain_len));
                let standard = builder.float(f64::from(stats.std_dev_chain_len));
                let expected = builder.float(f64::from(stats.std_dev_expected));
                // nlocks is 1 without fine locking and DB_HASH_LOCK_CNT (64) when
                // write_concurrency is true or auto. Port of erl_db_hash.c
                // (db_create_hash) and erl_db_hash.h:54, OTP-29.1.1.
                let locks = if self.write_concurrency() == WriteConcurrency::Disabled {
                    1
                } else {
                    storage.lock_count() as i64
                };
                Ok(builder.tuple(&[
                    Term::small(storage.nactive() as i64).ok_or(EtsError::BadArg)?,
                    avg,
                    standard,
                    expected,
                    Term::small(stats.min_chain_len as i64).unwrap(),
                    Term::small(stats.max_chain_len as i64).unwrap(),
                    Term::small(stats.kept_items as i64).unwrap(),
                    Term::small(locks).unwrap(),
                ]))
            }
        }
    }

    /// The table header, the backend's `db_print` and the table information.
    // Port of erts/emulator/beam/erl_db.c (print_table), OTP-29.1.1.
    fn print_table(&self, common: &DbTableCommon, to: &mut dyn std::io::Write, show: bool) {
        use crate::erl_printf::{erts_print_term, erts_printf_buf, erts_println};
        let mut hf = VecHeap::new();
        let tid = if self.db_table().is_named() {
            Term::atom(common.the_name())
        } else {
            common.tid_term(&mut hf)
        };
        erts_printf_buf(to, b"Table: ");
        erts_print_term(to, tid, -1);
        erts_printf_buf(to, b"\nName: ");
        erts_print_term(to, Term::atom(common.the_name()), -1);
        erts_printf_buf(to, b"\n");
        (common.meth.db_print)(to, show, self);
        let counters = self.counters();
        erts_println!(
            to,
            "Objects: {}",
            counters.read_approx(NITEMS_COUNTER_ID) as i32
        );
        let memory = counters.read_approx(MEM_COUNTER_ID) as usize;
        erts_println!(to, "Words: {}", memory.div_ceil(size_of::<u64>()));
        for (label, item) in [
            ("Type", atoms::TYPE),
            ("Protection", atoms::PROTECTION),
            ("Compressed", atoms::COMPRESSED),
            ("Write Concurrency", atoms::WRITE_CONCURRENCY),
            ("Read Concurrency", atoms::READ_CONCURRENCY),
        ] {
            erts_printf_buf(to, label.as_bytes());
            erts_printf_buf(to, b": ");
            if let Ok(value) = self.info_item(common, item, &mut hf) {
                erts_print_term(to, value, -1);
            }
            erts_printf_buf(to, b"\n");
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
    fn hash_resize_state(&self) -> Option<&AtomicUsize> {
        self.db_table().hash_resize_state()
    }
}

impl TableReadGuard<'_> {
    /// Look up the key in an object without copying the object into table storage.
    pub fn member_object(&self, object: Term) -> Result<bool, EtsError> {
        let key = key_of(object, self.keypos())?;
        Ok((self.common().meth.db_member)(self, key))
    }
}

impl TableWriteGuard<'_> {
    /// Store one object and return extra reductions spent comparing same-key bag objects.
    // Port of erts/emulator/beam/erl_db_hash.c (db_put_dbterm_hash), OTP-29.1.1.
    pub fn insert_prepared_counted(&mut self, prepared: PreparedObject) -> usize {
        (self.common().meth.db_put_dbterm)(self, prepared)
    }
}

impl TableReadGuard<'_> {
    /// Look up one already prepared key without copying the object.
    // Port of erts/emulator/beam/erl_db.c (ets_insert_new_2_dbterm_list_has_member), OTP-29.1.1.
    pub fn member_prepared(&self, prepared: &PreparedObject) -> bool {
        (self.common().meth.db_member)(self, prepared.stored.key(self.keypos()))
    }
}

impl TableWriteGuard<'_> {
    /// Whether this table still owns the calling process's list-insert continuation.
    // Port of erts/emulator/beam/erl_db.c (ets_insert_2_list_driver), OTP-29.1.1.
    pub(crate) fn has_insert_continuation(&self, info: &InsertListInfo) -> bool {
        self.common()
            .continuation_ctx
            .get()
            .is_some_and(|ctx| std::ptr::eq(ctx, info))
    }

    fn set_busy(&mut self, busy: bool) {
        let common = self.common();
        let status = common.status.get();
        let status = if busy {
            (status & !DB_PROTECTION) | DB_BUSY
        } else {
            (status & !DB_BUSY) | (common.r#type & DB_PROTECTION)
        };
        common.status.set(status);
        if busy {
            common.access_changed();
        }
    }

    /// Make the next caller continue releasing the table's objects.
    // Port of erts/emulator/beam/erl_db.c (ets_internal_delete_all_2), OTP-29.1.1.
    pub fn begin_busy_delete_all(&mut self) {
        self.set_busy(true);
    }

    /// Install the remaining objects of a trapping list insert, which other processes then help
    /// insert. The trapped process retains the result in the same context.
    // Port of erts/emulator/beam/erl_db.c (ets_insert_2_list_driver installs
    // `continuation_ctx`), OTP-29.1.1.
    pub(crate) fn begin_busy_insert_list(
        &mut self,
        pending: std::collections::VecDeque<PreparedObject>,
        member_cursor: Option<usize>,
        destroy_copied: bool,
        owner: MagicBin,
    ) {
        let info = owner
            .downcast_ref::<InsertListInfo>()
            .expect("list insert magic payload");
        info.continuation_state.set(Some(InsertListCtx {
            pending,
            member_cursor,
            destroy_copied,
        }));
        self.set_busy(true);
        self.common().continuation_ctx.install(owner);
    }
}

impl TableWriteGuard<'_> {
    /// Set `DB_DELETE` before changing ownership or identity.
    // Port of erts/emulator/beam/erl_db.c (ets_delete_1), OTP-29.1.1.
    pub fn mark_deleted(&mut self) {
        let common = self.common();
        common
            .status
            .set((common.status.get() & !(DB_PROTECTION | DB_BUSY)) | DB_DELETE);
        common.continuation_ctx.clear();
    }

    /// Replace the owner while both the table and recipient are locked.
    // Port of erts/emulator/beam/erl_db.c (ets_give_away_3), OTP-29.1.1.
    pub fn set_owner(&mut self, pid: Term) {
        self.common().owner.set(pid);
    }

    /// Do a slice of the busy operation. `reds` counts down by the work done (a negative value
    /// on return means the slice ran out). Returns whether the table is usable again.
    // Port of erts/emulator/beam/erl_db.c (delete_all_objects_continue) and
    // :2161-2200 (ets_insert_2_list_continuation), OTP-29.1.1.
    pub fn continue_busy(&mut self, reds: &mut isize) -> bool {
        let common = self.common();
        if common.status.get() & (DB_DELETE | DB_BUSY) != DB_BUSY {
            return true;
        }
        let Some(info) = common.continuation_ctx.get() else {
            self.delete_all_objects_continue(reds);
            if *reds >= 0 {
                self.set_busy(false);
            }
            return *reds >= 0;
        };
        let mut ctx = info.continuation_state.take().expect("busy insert state");
        const ITERATIONS_PER_RED: isize = 8;
        let mut loops = (*reds).max(0) * ITERATIONS_PER_RED;
        if let Some(mut index) = ctx.member_cursor {
            while index < ctx.pending.len() {
                loops -= 1;
                if loops <= 0 {
                    ctx.member_cursor = Some(index);
                    *reds = loops / ITERATIONS_PER_RED;
                    info.continuation_state.set(Some(ctx));
                    return false;
                }
                if self.member_prepared(&ctx.pending[index]) {
                    ctx.member_cursor = None;
                    ctx.destroy_copied = true;
                    break;
                }
                index += 1;
            }
            if index == ctx.pending.len() {
                ctx.member_cursor = None;
            }
        }
        if ctx.destroy_copied {
            while !ctx.pending.is_empty() {
                loops -= 1;
                if loops <= 0 {
                    *reds = loops / ITERATIONS_PER_RED;
                    info.continuation_state.set(Some(ctx));
                    return false;
                }
                drop(ctx.pending.pop_front());
            }
            *reds = loops / ITERATIONS_PER_RED;
            info.return_value.store(
                Term::atom(atoms::FALSE).tagged_word(),
                AtomicOrdering::Release,
            );
            common.continuation_ctx.clear();
            self.set_busy(false);
            return true;
        }
        while !ctx.pending.is_empty() {
            loops -= 1;
            if loops <= 0 {
                *reds = loops / ITERATIONS_PER_RED;
                info.continuation_state.set(Some(ctx));
                return false;
            }
            let prepared = ctx.pending.pop_front().unwrap();
            let extra_reds = self.insert_prepared_counted(prepared);
            loops -= 1 + extra_reds as isize;
            if loops <= 0 {
                *reds = loops / ITERATIONS_PER_RED;
                info.continuation_state.set(Some(ctx));
                return false;
            }
        }
        *reds = loops / ITERATIONS_PER_RED;
        info.return_value.store(
            Term::atom(atoms::TRUE).tagged_word(),
            AtomicOrdering::Release,
        );
        common.continuation_ctx.clear();
        self.set_busy(false);
        true
    }
}

impl TableReadGuard<'_> {
    /// Whether another operation must finish before this table may be used.
    pub fn is_busy(&self) -> bool {
        self.common().status.get() & DB_BUSY != 0
    }
}

impl TableWriteGuard<'_> {
    /// Insert prepared objects in order while `loops` lasts.
    pub fn insert_prepared_batch(
        &mut self,
        pending: &mut std::collections::VecDeque<PreparedObject>,
        loops: &mut isize,
    ) {
        while !pending.is_empty() {
            // YCF consumes the loop reduction before removing the next dbterm.
            *loops -= 1;
            if *loops <= 0 {
                return;
            }
            let prepared = pending.pop_front().unwrap();
            let extra_reds = self.insert_prepared_counted(prepared);
            // db_put_dbterm starts with one consumed reduction. Hash bags add one for each
            // same-key object compared before the match or end of its key run.
            *loops -= 1 + extra_reds as isize;
            if *loops <= 0 {
                return;
            }
        }
    }

    /// Release copied list objects while charging the yieldable destroy loop.
    // Port of erts/emulator/beam/erl_db.c (ets_insert_2_list_destroy_copied_dbterms), OTP-29.1.1.
    pub fn destroy_prepared_batch(
        &mut self,
        pending: &mut std::collections::VecDeque<PreparedObject>,
        loops: &mut isize,
    ) {
        while !pending.is_empty() {
            *loops -= 1;
            if *loops <= 0 {
                return;
            }
            drop(pending.pop_front());
        }
    }
}

impl<'a> TableWriteGuard<'a> {
    fn hash_resize_state(&self) -> Option<&'a AtomicUsize> {
        self.db_table().hash_resize_state()
    }

    /// Release the backend of an empty table whose name was already in use.
    // Port of erts/emulator/beam/erl_db.c (ets_new_2), OTP-29.1.1.
    pub(crate) fn db_free_empty_table(&mut self) {
        (self.common().meth.db_free_empty_table)(self)
    }

    /// Continue releasing objects, recreating the backend before restoring access.
    // Port of erts/emulator/beam/erl_db.c (delete_all_objects_continue), OTP-29.1.1.
    pub fn delete_all_objects_continue(&mut self, reds: &mut isize) {
        (self.common().meth.db_delete_all_objects)(self, reds, None)
    }
}

impl TableWriteGuard<'_> {
    /// `tb->common.status &= ~(DB_PRIVATE|DB_PROTECTED|DB_PUBLIC); tb->common.status |= protection`.
    // Port of erts/emulator/beam/erl_db.c (ets_setopts_2), OTP-29.1.1.
    pub(crate) fn set_protection(&mut self, protection: Protection) {
        let common = self.common();
        common.open_private_lookups();
        common
            .status
            .set((common.status.get() & !DB_PROTECTION) | protection.status_bits());
        common.access_changed();
    }

    /// `tb->common.heir = heir`.
    // Port of erts/emulator/beam/erl_db.c (set_heir, ets_delete_1), OTP-29.1.1.
    pub(crate) fn set_heir_term(&mut self, heir: Term) {
        self.common().heir.set(heir);
    }

    /// `tb->common.heir_started_interval = started_interval`.
    // Port of erts/emulator/beam/erl_db.c (set_heir), OTP-29.1.1.
    pub(crate) fn set_heir_started_interval(&mut self, started_interval: u64) {
        self.common().heir_started_interval.set(started_interval);
    }

    /// `tb->common.heir_data = heir_data`, a non-immediate value first copied into a
    /// `DbTerm` one-tuple of `ERTS_ALC_T_DB_HEIR_DATA` counted on the table. The previous
    /// value was released by `free_heir_data` (or the table is new).
    // Port of erts/emulator/beam/erl_db.c (set_heir), OTP-29.1.1.
    pub(crate) fn set_heir_data(&mut self, heir_data: Term) {
        let heir_data = dbterm::HeirData::new(self.counters(), heir_data);
        drop(self.common().heir_data.replace(heir_data));
    }
}

impl TableReadGuard<'_> {
    /// Remove pseudo-deleted objects of a fine-locked hash table under its read lock.
    // Port of erts/emulator/beam/erl_db_hash.c (db_unfix_table_hash), OTP-29.1.1.
    pub(crate) fn db_unfix_table_hash(&self) -> isize {
        hash::HashTableWrite::FineLocked(
            self.hash(),
            HashWriter::new(self.common()),
            self.hash_resize_state(),
        )
        .unfix(|| self.is_fixed())
    }

    /// `IS_HASH_TABLE(tb->common.status) && erts_atomic_read_nob(&tb->hash.fixdel) != NULL`.
    pub(crate) fn has_fixdel(&self) -> bool {
        self.db_table().is_hash_table() && self.hash().has_fixed_deletions()
    }
}

impl TableWriteGuard<'_> {
    /// Remove pseudo-deleted objects of a hash table under its write lock.
    // Port of erts/emulator/beam/erl_db_hash.c (db_unfix_table_hash), OTP-29.1.1.
    pub(crate) fn db_unfix_table_hash(&mut self) -> isize {
        let common = self.common();
        let counters = HashWriter::new(common);
        let fixed = &common.fix_count;
        self.hash_mut()
            .unfix(counters, || fixed.load(AtomicOrdering::Acquire) != 0)
    }
}

impl TableWriteGuard<'_> {
    /// Release the heir's gift copy. As erts, only while an heir is named: a gift copied by
    /// `set_heir` for a heir that was not alive (`tb->common.heir = am_none`) is never
    /// released and stays in the table's memory counter (`ets:info(T, memory)` of erl
    /// 29.1.1 shows it).
    // Port of erts/emulator/beam/erl_db.c (free_heir_data), OTP-29.1.1.
    pub fn free_heir_data(&mut self) {
        let common = self.common();
        // `#ifdef DEBUG tb->common.heir_data = am_undefined`: the cell keeps no owner of the
        // released block.
        let undefined =
            dbterm::HeirData::new(self.counters(), Term::atom(arinsal_term::atoms::UNDEFINED));
        let heir_data = common.heir_data.replace(undefined);
        if common.heir.get() != Term::atom(arinsal_term::atoms::NONE) {
            heir_data.free(self.counters());
        } else {
            std::mem::forget(heir_data);
        }
    }
}

/// Access to the process-global ETS metadata and scheduler table lists.
#[derive(Default)]
pub struct Db;

/// A table identity backed by its nullable magic-binary table pointer.
///
/// Port of erts/emulator/beam/erl_db.c (`tid2tab`, `btid2tab`), OTP-29.1.1.
#[derive(Clone)]
struct SharedTable(arinsal_term::MagicBin);

/// The nullable `DbTable *` carried by an ETS tid magic binary.
// Port of erts/emulator/beam/erl_db.c (`make_btid`, `btid2tab`), OTP-29.1.1.
#[repr(transparent)]
struct TableReference {
    table: raw::TablePointer,
}

fn finalize_table_tid(_: &arinsal_term::MagicRef, reference: &mut TableReference) -> bool {
    // Port of erts/emulator/beam/erl_db.c (`db_table_tid_destructor`): the table pointer must
    // already be NULL when the last reference to the tid binary is released.
    assert!(reference.table.is_null());
    true
}

arinsal_term::magic_payload!(TableReference => db_table_tid_destructor, finalize_table_tid);

/// `tb` of `ets_new_2` from its allocation to `save_sched_table`: no other thread can reach
/// the table yet, so `set_heir` writes its fields without `db_lock`, as erts does.
// Port of erts/emulator/beam/erl_db.c (ets_new_2), OTP-29.1.1.
pub struct NewTable(DbTablePtr);

impl NewTable {
    /// `erts_db_alloc(ERTS_ALC_T_DB_TABLE)`, the `tb->common` fields, `db_create` and
    /// `make_btid`, with the reference numbers of the creating scheduler. `ets_new_2` has
    /// already rejected every bad option.
    // Port of erts/emulator/beam/erl_db.c (ets_new_2, make_btid), OTP-29.1.1.
    pub fn new(options: TableOptions, refn: [u32; 3]) -> Self {
        // Port of erts/emulator/beam/erl_db.c (make_btid), OTP-29.1.1.
        let btid = MagicBin::create_magic_indirection(
            TableReference {
                table: raw::TablePointer::new(),
            },
            Some(refn),
        );
        let (common, number_of_locks) = DbTable::ets_new_common(options, btid);
        let table = raw::db_alloc_table(common, number_of_locks);
        table
            .table()
            .common()
            .btid
            .downcast_ref::<TableReference>()
            .expect("a table tid magic binary has its indirection payload")
            .table
            .store(Some(table.table()));
        Self(table)
    }

    /// The fields of the unpublished table, as `ets_new_2` writes them through `tb`.
    pub(crate) fn with_write<R>(&self, f: impl FnOnce(&mut TableWriteGuard<'_>) -> R) -> R {
        self.0.table().with_exclusive_access(f)
    }

    /// `tb` once `ets_new_2` publishes it with `save_sched_table`.
    pub(crate) fn into_table(self) -> DbTablePtr {
        self.0
    }
}

impl SharedTable {
    fn from_magic(magic: MagicBin) -> Self {
        Self(magic)
    }

    fn is_live(&self) -> bool {
        self.table_pointer().is_some()
    }

    fn table_address(&self) -> usize {
        self.table_pointer()
            .map_or(0, |table| table.as_ptr() as usize)
    }

    fn table_pointer(&self) -> Option<NonNull<DbTable>> {
        self.0
            .downcast_ref::<TableReference>()
            .and_then(|reference| reference.table.pointer())
    }

    fn table_ref(&self) -> Option<&DbTable> {
        self.0
            .downcast_ref::<TableReference>()
            .and_then(|reference| reference.table.read())
    }

    /// The table's reference term, whose magic indirection resolves the live table allocation.
    pub fn to_term<H: HeapAlloc>(&self, dst: &mut H) -> Term {
        TermBuilder::new(dst).magic_ref(self.0.clone())
    }

    /// Whether both handles are the same table.
    pub fn ptr_eq(a: &Self, b: &Self) -> bool {
        MagicBin::ptr_eq(&a.0, &b.0)
    }
}

impl std::ops::Deref for SharedTable {
    type Target = DbTable;

    fn deref(&self) -> &DbTable {
        self.table_ref()
            .expect("a table lock requires a live magic indirection")
    }
}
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
    let objects = (tb.common().meth.db_get)(tb, key, ProcessHeapHandle(&mut *ret.0));
    if objects.is_non_value() {
        return Err(EtsError::BadArg);
    }
    Ok(TermBuilder::new(ret).tuple2(key, objects))
}

/// The record `db_lookup_dbterm` holds for `update_counter`/`update_element` until
/// `db_finalize_dbterm`: `tb`, the `dbterm`/`new_size`/`flags`/`old_tpl` part, then the `bp`
/// and lock fields of the backend in `u`.
// Port of erts/emulator/beam/erl_db_util.h (DbUpdateHandle), OTP-29.1.1.
pub(crate) struct DbUpdateHandle<'h> {
    pub(in crate::db) tb: &'h DbTable,
    pub(in crate::db) update: DbUpdateTerm,
    pub(in crate::db) u: DbUpdateU<'h>,
}

/// `DbUpdateHandle.u` with `bp`: the member of the table's backend.
pub(in crate::db) enum DbUpdateU<'h> {
    Hash(hash::HashDbHandle<'h>),
    Tree(dbterm::TreeDbHandle<'h>),
    /// The handle, with the tree for the base-node adaptation.
    CATree(catree::CATreeDbHandle<'h>, &'h CATree),
}

impl DbUpdateHandle<'_> {
    /// `handle->dbterm` and the update state around it.
    #[inline(always)]
    fn record(&mut self) -> (&mut StoredTerm, &mut DbUpdateTerm) {
        self.update.record()
    }

    /// The verify and update loops of `do_update_element` on the held record.
    // Port of erts/emulator/beam/erl_db.c (do_update_element), OTP-29.1.1.
    pub(crate) fn do_update_element(&mut self, updates: Term) -> Result<(), EtsError> {
        let tb = self.tb;
        update_element_record(self.record(), updates, tb)
    }

    /// The verify and update loops of `do_update_counter` on the held record; the result is
    /// built on the process heap.
    // Port of erts/emulator/beam/erl_db.c (do_update_counter), OTP-29.1.1.
    #[inline(always)]
    pub(crate) fn do_update_counter(
        &mut self,
        operations: Term,
        return_list: bool,
        heap: &mut crate::ProcessHeap,
    ) -> Result<Term, EtsError> {
        let tb = self.tb;
        update_counter_record(self.record(), tb, operations, return_list, heap)
    }
}

/// The backend operations a table reaches through `tb->common.meth`. Record operations that
/// may change the table take the `db_lock` result, whose kind is `tb->common.is_thread_safe`.
// Port of erts/emulator/beam/erl_db_util.h (DbTableMethod), OTP-29.1.1.
pub(crate) struct DbTableMethod {
    /// Build the backend member in the allocated table. The `usize` is the `number_of_locks`
    /// that `ets_new_2` stores in `tb->hash.nlocks` before the call (0 unless
    /// `debug_hash_fixed_number_of_locks`).
    pub(in crate::db) db_create:
        fn(&mut std::mem::MaybeUninit<raw::DbTableSuffix>, &DbTableCommon, usize),
    pub(crate) db_first: DbFirst,
    pub(crate) db_next: DbNext,
    pub(crate) db_last: DbFirst,
    pub(crate) db_prev: DbNext,
    /// Store `obj`; with `key_clash_fail` an existing key leaves the table unchanged and the
    /// result is `false`. A bag's key chain walk adds one to `*consumed_reds_p` per object it
    /// passes (`SWord *consumed_reds_p`).
    pub(crate) db_put: fn(&mut TableGuard<'_>, Term, bool, &mut isize) -> Result<bool, EtsError>,
    pub(crate) db_get: fn(&TableReadGuard<'_>, Term, ProcessHeapHandle<'_>) -> Term,
    /// The one-based element `ndex` of the object at the key, a list of them for a bag.
    pub(crate) db_get_element:
        fn(&TableReadGuard<'_>, Term, usize, &mut ProcessHeapHandle<'_>) -> Result<Term, EtsError>,
    pub(crate) db_member: fn(&TableReadGuard<'_>, Term) -> bool,
    pub(crate) db_erase: fn(&mut TableGuard<'_>, Term),
    pub(crate) db_erase_object: fn(&mut TableGuard<'_>, Term) -> Result<(), EtsError>,
    /// The objects of a slot as a list, `None` at the end of the table.
    pub(crate) db_slot: fn(
        &TableReadGuard<'_>,
        usize,
        &mut ProcessHeapHandle<'_>,
    ) -> Result<Option<Term>, EtsError>,
    /// Start a select of up to `chunk_size` results per page (0: all); traps as the
    /// backend's select continuation.
    pub(crate) db_select_chunk: DbSelectChunk,
    /// Print the backend part of `ets:info(T, data)` and of `db_info`; `show` adds the
    /// objects.
    pub(in crate::db) db_print: fn(&mut dyn std::io::Write, bool, &TableReadGuard<'_>),
    pub(crate) db_select: DbSelect,
    pub(crate) db_select_delete: DbSelectModify,
    /// Resume a trapped select or the continuation of a page; a trap continuation's
    /// safety replaces `*safety_p`.
    pub(crate) db_select_continue: DbSelectContinue,
    pub(crate) db_select_delete_continue: DbSelectModifyContinue,
    pub(crate) db_select_count: DbSelectCount,
    pub(crate) db_select_count_continue: DbSelectContinue,
    pub(crate) db_select_replace: DbSelectModify,
    pub(crate) db_select_replace_continue: DbSelectModifyContinue,
    pub(crate) db_take:
        fn(&mut TableGuard<'_>, Term, &mut ProcessHeapHandle<'_>) -> Result<Term, EtsError>,
    /// Store an object copied by `db_eterm_to_dbterm` under the exclusive table lock and
    /// return the extra reductions spent comparing same-key bag objects.
    pub(in crate::db) db_put_dbterm: fn(&mut TableWriteGuard<'_>, PreparedObject) -> usize,
    /// Release objects under the write lock while `reds` lasts. The first call of
    /// `ets:internal_delete_all/2` passes `nitems_holder_wb` to get the item count holder.
    pub(crate) db_delete_all_objects: DbDeleteAllObjects,
    pub(crate) db_delete_all_objects_get_nitems_from_holder:
        fn(Term, &mut ProcessHeapHandle<'_>) -> Result<Term, EtsError>,
    /// `db_free_empty_table` under the write lock.
    pub(in crate::db) db_free_empty_table: fn(&mut TableWriteGuard<'_>),
    /// `db_free_table_continue` with exclusive access to the backend.
    pub(in crate::db) db_free_table_continue: fn(&mut TableWriteGuard<'_>, &mut isize),
    /// Call `func` for every stored object.
    pub(in crate::db) db_foreach_offheap: DbForeachOffheap,
    pub(crate) db_get_binary_info:
        fn(&TableReadGuard<'_>, Term, &mut ProcessHeapHandle<'_>) -> Result<Term, EtsError>,
    pub(crate) db_raw_first: DbFirst,
    pub(crate) db_raw_next: DbNext,
    pub(crate) db_first_lookup: DbFirstLookup,
    pub(crate) db_next_lookup: DbNextLookup,
    pub(crate) db_last_lookup: DbFirstLookup,
    pub(crate) db_prev_lookup: DbNextLookup,
    /// Hold the record of `key` for an update, or of `obj` (the key put in) inserted when the
    /// key is absent. `None` without `obj` when the key is absent.
    pub(crate) db_lookup_dbterm: DbLookupDbterm,
    /// Required after every `db_lookup_dbterm` that returned a handle. A new object of a
    /// failed update (`ok` false) is removed again.
    pub(crate) db_finalize_dbterm: fn(bool, &mut DbUpdateHandle<'_>),
}

/// `db_lookup_dbterm(p, tb, key, obj, handle)`: the handle is the caller's uninitialized stack
/// slot (`DbUpdateHandle handle;` in erl_db.c), the result the filled handle or `None` for a
/// missing key. The slot is never dropped: `db_finalize_dbterm` releases what the handle holds.
type DbLookupDbterm = for<'h, 'o> fn(
    &'h mut TableGuard<'_>,
    Term,
    Option<Term>,
    &mut crate::ProcessHeap,
    &'o mut std::mem::MaybeUninit<DbUpdateHandle<'h>>,
) -> Result<Option<&'o mut DbUpdateHandle<'h>>, EtsError>;

/// `db_select_chunk(p, tb, tid, pattern, chunk_size, reverse, ret, safety)`.
pub(crate) type DbSelectChunk = fn(
    &mut crate::CP<'_>,
    &TableReadGuard<'_>,
    Term,
    Term,
    usize,
    bool,
    IterSafety,
) -> Result<Term, EtsError>;
/// `db_select(p, tb, tid, pattern, reverse, ret, safety)`.
pub(crate) type DbSelect = fn(
    &mut crate::CP<'_>,
    &TableReadGuard<'_>,
    Term,
    Term,
    bool,
    IterSafety,
) -> Result<Term, EtsError>;
/// `db_select_count(p, tb, tid, pattern, ret, safety)`.
pub(crate) type DbSelectCount =
    fn(&mut crate::CP<'_>, &TableReadGuard<'_>, Term, Term, IterSafety) -> Result<Term, EtsError>;
/// `db_select_continue(p, tb, continuation, ret, safety_p)` and `db_select_count_continue`.
pub(crate) type DbSelectContinue =
    fn(&mut crate::CP<'_>, &TableReadGuard<'_>, Term, &mut IterSafety) -> Result<Term, EtsError>;
/// `db_select_delete`/`db_select_replace(p, tb, tid, pattern, ret, safety)` under
/// `LCK_WRITE_REC`.
pub(crate) type DbSelectModify =
    fn(&mut crate::CP<'_>, &mut TableGuard<'_>, Term, Term, IterSafety) -> Result<Term, EtsError>;
/// `db_select_delete_continue`/`db_select_replace_continue(p, tb, continuation, ret,
/// safety_p)`.
pub(crate) type DbSelectModifyContinue =
    fn(&mut crate::CP<'_>, &mut TableGuard<'_>, Term, &mut IterSafety) -> Result<Term, EtsError>;
/// `db_foreach_offheap(tb, func, arg)`: `func` with its `arg` is the closure.
type DbForeachOffheap = fn(&TableReadGuard<'_>, &mut dyn FnMut(usize));
/// `db_delete_all_objects(p, tb, reds, nitems_holder_wb)`.
type DbDeleteAllObjects =
    fn(&mut TableWriteGuard<'_>, &mut isize, Option<(&mut ProcessHeapHandle<'_>, &mut Term)>);
/// `db_first`/`db_last`/`db_raw_first`: the edge key, `None` for an empty table.
type DbFirst =
    fn(&TableReadGuard<'_>, &mut ProcessHeapHandle<'_>) -> Result<Option<Term>, EtsError>;
/// `db_next`/`db_prev`/`db_raw_next`: the adjacent key, `None` at the end of the table.
type DbNext =
    fn(&TableReadGuard<'_>, Term, &mut ProcessHeapHandle<'_>) -> Result<Option<Term>, EtsError>;
/// `db_first_lookup`/`db_last_lookup`: `{Key, Objects}` or `'$end_of_table'`.
type DbFirstLookup = fn(&TableReadGuard<'_>, &mut ProcessHeapHandle<'_>) -> Result<Term, EtsError>;
/// `db_next_lookup`/`db_prev_lookup`: `{Key, Objects}` or `'$end_of_table'`.
type DbNextLookup =
    fn(&TableReadGuard<'_>, Term, &mut ProcessHeapHandle<'_>) -> Result<Term, EtsError>;

/// `db_hash`.
// Port of erts/emulator/beam/erl_db_hash.c (db_hash), OTP-29.1.1.
pub(in crate::db) static DB_HASH: DbTableMethod = DbTableMethod {
    db_create: raw::DbTableSuffix::db_create_hash,
    db_first: hash::db_first_hash,
    db_next: hash::db_next_hash,
    db_last: hash::db_first_hash,
    db_prev: hash::db_next_hash,
    db_put: hash::db_put_hash,
    db_get: hash::db_get_hash,
    db_get_element: hash::db_get_element_hash,
    db_member: hash::db_member_hash,
    db_erase: hash::db_erase_hash,
    db_erase_object: hash::db_erase_object_hash,
    db_slot: hash::db_slot_hash,
    db_select_chunk: hash_select::db_select_chunk_hash,
    db_select: hash_select::db_select_hash,
    db_select_delete: hash_select::db_select_delete_hash,
    db_select_continue: hash_select::db_select_continue_hash,
    db_select_delete_continue: hash_select::db_select_delete_continue_hash,
    db_select_count: hash_select::db_select_count_hash,
    db_select_count_continue: hash_select::db_select_count_continue_hash,
    db_select_replace: hash_select::db_select_replace_hash,
    db_select_replace_continue: hash_select::db_select_replace_continue_hash,
    db_print: hash::db_print_hash,
    db_take: hash::db_take_hash,
    db_put_dbterm: hash::db_put_dbterm_hash,
    db_delete_all_objects: hash::db_delete_all_objects_hash,
    db_delete_all_objects_get_nitems_from_holder:
        hash::db_delete_all_objects_get_nitems_from_holder_hash,
    db_free_empty_table: hash::db_free_empty_table_hash,
    db_free_table_continue: hash::db_free_table_continue_hash,
    db_foreach_offheap: hash::db_foreach_offheap_hash,
    db_get_binary_info: hash::db_get_binary_info_hash,
    db_raw_first: hash::db_raw_first_hash,
    db_raw_next: hash::db_raw_next_hash,
    db_first_lookup: hash::db_first_lookup_hash,
    db_next_lookup: hash::db_next_lookup_hash,
    db_last_lookup: hash::db_first_lookup_hash,
    db_lookup_dbterm: hash::db_lookup_dbterm_hash,
    db_finalize_dbterm: hash::db_finalize_dbterm_hash,
    db_prev_lookup: hash::db_next_lookup_hash,
};

/// `db_tree`.
// Port of erts/emulator/beam/erl_db_tree.c (db_tree), OTP-29.1.1.
pub(in crate::db) static DB_TREE: DbTableMethod = DbTableMethod {
    db_create: raw::DbTableSuffix::db_create_tree,
    db_first: tree::db_first_tree,
    db_next: tree::db_next_tree,
    db_last: tree::db_last_tree,
    db_prev: tree::db_prev_tree,
    db_put: tree::db_put_tree,
    db_get: tree::db_get_tree,
    db_get_element: tree::db_get_element_tree,
    db_member: tree::db_member_tree,
    db_erase: tree::db_erase_tree,
    db_erase_object: tree::db_erase_object_tree,
    db_slot: tree::db_slot_tree,
    db_select_chunk: tree_select::db_select_chunk_tree_common,
    db_select: tree_select::db_select_tree_common,
    db_select_delete: tree_select::db_select_delete_tree_common,
    db_select_continue: tree_select::db_select_continue_tree_common,
    db_select_delete_continue: tree_select::db_select_delete_continue_tree_common,
    db_select_count: tree_select::db_select_count_tree_common,
    db_select_count_continue: tree_select::db_select_count_continue_tree_common,
    db_select_replace: tree_select::db_select_replace_tree_common,
    db_select_replace_continue: tree_select::db_select_replace_continue_tree_common,
    db_print: tree::db_print_tree,
    db_take: tree::db_take_tree,
    db_put_dbterm: tree::db_put_dbterm_tree,
    db_delete_all_objects: tree::db_delete_all_objects_tree,
    db_delete_all_objects_get_nitems_from_holder:
        tree::db_delete_all_objects_get_nitems_from_holder_tree,
    db_free_empty_table: tree::db_free_empty_table_tree,
    db_free_table_continue: tree::db_free_table_continue_tree,
    db_foreach_offheap: tree::db_foreach_offheap_tree,
    db_get_binary_info: tree::db_get_binary_info_tree,
    db_raw_first: tree::db_first_tree,
    db_raw_next: tree::db_next_tree,
    db_first_lookup: tree::db_first_lookup_tree,
    db_next_lookup: tree::db_next_lookup_tree,
    db_last_lookup: tree::db_last_lookup_tree,
    db_lookup_dbterm: tree::db_lookup_dbterm_tree,
    db_finalize_dbterm: tree::db_finalize_dbterm_tree,
    db_prev_lookup: tree::db_prev_lookup_tree,
};

/// `db_catree`.
// Port of erts/emulator/beam/erl_db_catree.c (db_catree), OTP-29.1.1.
pub(in crate::db) static DB_CATREE: DbTableMethod = DbTableMethod {
    db_create: raw::DbTableSuffix::db_create_catree,
    db_first: catree::db_first_catree,
    db_next: catree::db_next_catree,
    db_last: catree::db_last_catree,
    db_prev: catree::db_prev_catree,
    db_put: catree::db_put_catree,
    db_get: catree::db_get_catree,
    db_get_element: catree::db_get_element_catree,
    db_member: catree::db_member_catree,
    db_erase: catree::db_erase_catree,
    db_erase_object: catree::db_erase_object_catree,
    db_slot: catree::db_slot_catree,
    db_select_chunk: tree_select::db_select_chunk_tree_common,
    db_select: tree_select::db_select_tree_common,
    db_select_delete: tree_select::db_select_delete_tree_common,
    db_select_continue: tree_select::db_select_continue_tree_common,
    db_select_delete_continue: tree_select::db_select_delete_continue_tree_common,
    db_select_count: tree_select::db_select_count_tree_common,
    db_select_count_continue: tree_select::db_select_count_continue_tree_common,
    db_select_replace: tree_select::db_select_replace_tree_common,
    db_select_replace_continue: tree_select::db_select_replace_continue_tree_common,
    db_print: catree::db_print_catree,
    db_take: catree::db_take_catree,
    db_put_dbterm: catree::db_put_dbterm_catree,
    db_delete_all_objects: catree::db_delete_all_objects_catree,
    db_delete_all_objects_get_nitems_from_holder:
        catree::db_delete_all_objects_get_nitems_from_holder_catree,
    db_free_empty_table: catree::db_free_table_catree,
    db_free_table_continue: catree::db_free_table_continue_catree,
    db_foreach_offheap: catree::db_foreach_offheap_catree,
    db_get_binary_info: catree::db_get_binary_info_catree,
    db_raw_first: catree::db_first_catree,
    db_raw_next: catree::db_next_catree,
    db_first_lookup: catree::db_first_lookup_catree,
    db_next_lookup: catree::db_next_lookup_catree,
    db_last_lookup: catree::db_last_lookup_catree,
    db_lookup_dbterm: catree::db_lookup_dbterm_catree,
    db_finalize_dbterm: catree::db_finalize_dbterm_catree,
    db_prev_lookup: catree::db_prev_lookup_catree,
};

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

/// Every scheduler can look up without the table lock.
const LOOKUPS_ALL: u16 = 0;
/// Lookups of this table always take the table lock. This and the greater values are no
/// scheduler number, and no lookup runs beside a write.
const LOOKUPS_LOCKED: u16 = u16::MAX - 2;
/// A table that has been private since its creation: only its owner looks up, and only its owner
/// writes, so a write never runs beside a lookup.
const LOOKUPS_OWNER: u16 = u16::MAX - 1;
/// No lookup without the table lock has been made yet.
const LOOKUPS_NONE: u16 = u16::MAX;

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

    /// Whether a lookup without the table lock can run beside the caller, a writer that holds
    /// the lock.
    #[inline(always)]
    pub(in crate::db) fn lookups_run_beside(&self) -> bool {
        let lookups = self.lookups.load(AtomicOrdering::Relaxed);
        lookups < LOOKUPS_LOCKED
            && (lookups == LOOKUPS_ALL || usize::from(lookups) != crate::erts_get_scheduler_id())
    }

    /// Other processes use a private table from now on, under the table lock: its protection
    /// changes, or a super user got access. A later `private` cannot stop a lookup that has
    /// already begun, so this is for good.
    pub(crate) fn open_private_lookups(&self) {
        if self.lookups.load(AtomicOrdering::Relaxed) == LOOKUPS_OWNER {
            self.lookups.store(LOOKUPS_ALL, AtomicOrdering::Release);
        }
    }

    /// The status or the name was changed under the write lock. What is written to the table
    /// from now on is not returned by a lookup that checked the old ones.
    fn access_changed(&self) {
        let changes = self.access_changes.load(AtomicOrdering::Relaxed);
        self.access_changes
            .store(changes.wrapping_add(1), AtomicOrdering::Release);
        // A release store does not order the stores after it.
        std::sync::atomic::fence(AtomicOrdering::Release);
    }

    /// Send lookups to the table lock until the returned status is stored back, also those that
    /// have begun and see a part of what follows. A change of several objects that is atomic to
    /// other processes runs like this; the caller holds the write lock.
    pub(crate) fn hide_from_lookups(&self) -> u32 {
        let status = self.status.get();
        self.status.set(status & !DB_PROTECTION);
        self.access_changed();
        status
    }

    /// End [`Self::hide_from_lookups`].
    pub(crate) fn show_to_lookups(&self, status: u32) {
        self.status.set(status);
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

    /// `lookup` made without the table lock, if the process `pid` can do that: the checks of
    /// `db_get_table_aux` hold, and still held when `lookup` returned.
    // Port of erts/emulator/beam/erl_db.c (db_get_table_aux: the access and name checks),
    // OTP-29.1.1.
    #[inline(always)]
    pub(crate) fn lockless<R>(
        &self,
        pid: Term,
        name: Option<Atom>,
        lookup: impl FnOnce(&Self) -> Option<R>,
    ) -> Option<R> {
        let common = self.common();
        if common.lookups.load(AtomicOrdering::Relaxed) == LOOKUPS_LOCKED {
            return None;
        }
        let changes = common.access_changes.load(AtomicOrdering::Acquire);
        if !self.permits_lockless(pid) || name.is_some_and(|name| self.name() != name) {
            return None;
        }
        let result = lookup(self)?;
        std::sync::atomic::fence(AtomicOrdering::Acquire);
        (common.access_changes.load(AtomicOrdering::Relaxed) == changes).then_some(result)
    }

    /// The access check of [`Self::lockless`], and whether this scheduler can look up.
    #[inline(always)]
    fn permits_lockless(&self, pid: Term) -> bool {
        let common = self.common();
        let status = common.status.acquire();
        // Until now writers may have changed and freed rows in place, without a word that a
        // lookup checks. The acquire makes all of that older than the first load of a row.
        let lookups = common.lookups.load(AtomicOrdering::Acquire);
        if lookups != LOOKUPS_ALL
            && lookups != LOOKUPS_OWNER
            && usize::from(lookups) != crate::erts_get_scheduler_id()
        {
            if status & (DB_PUBLIC | DB_PROTECTED) != 0 {
                self.share_lookups();
            }
            return false;
        }
        status & (DB_PUBLIC | DB_PROTECTED) != 0
            || status & DB_PRIVATE != 0 && common.owner.get() == pid
    }

    /// The first lookup from this scheduler: one scheduler looks up without the lock, then all.
    /// The write lock waits for the writers that still assume that no lookup runs beside them.
    /// The one that frees a deleted table holds no lock, so a table without access stays as it is.
    #[cold]
    #[inline(never)]
    fn share_lookups(&self) {
        let table = self.write();
        let common = self.common();
        if common.status.get() & DB_PROTECTION != 0 {
            let first = common.lookups.load(AtomicOrdering::Relaxed) == LOOKUPS_NONE;
            let scheduler = crate::erts_get_scheduler_id() as u16;
            common.lookups.store(
                if first { scheduler } else { LOOKUPS_ALL },
                AtomicOrdering::Release,
            );
        }
        table.unlock();
    }

    /// `db_get` of a hash table without a lock; `None` sends the caller to the locked lookup.
    #[inline(always)]
    pub(crate) fn lookup_lockless(&self, key: Term, ret: ProcessHeapHandle<'_>) -> Option<Term> {
        hash::db_get_hash_lockless(self, key, ret)
    }

    /// `db_get_element` of a hash table without a lock.
    #[inline(always)]
    pub(crate) fn lookup_element_lockless(
        &self,
        key: Term,
        ndex: usize,
        ret: &mut ProcessHeapHandle<'_>,
    ) -> Option<Result<Term, EtsError>> {
        hash::db_get_element_hash_lockless(self, key, ndex, ret)
    }

    /// `db_member` of a hash table without a lock.
    #[inline(always)]
    pub(crate) fn member_lockless(&self, key: Term) -> Option<bool> {
        hash::db_member_hash_lockless(self, key)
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

    /// Remove a named-table entry while retaining or reacquiring LCK_WRITE.
    // Port of erts/emulator/beam/erl_db.c (remove_named_tab), OTP-29.1.1.
    pub fn remove_named_tab<'a>(
        table_lock: &'a DbTable,
        mut table: TableWriteGuard<'a>,
    ) -> TableWriteGuard<'a> {
        if table_lock.is_named() {
            // Port of erl_db.c (remove_named_tab), OTP-29.1.1. A rename takes the name
            // lock first, so release the table lock before waiting on a busy name lock.
            let name = table_lock.name();
            let _name_lock = if db_lock_free() {
                None
            } else {
                let lock = raw::meta_name_tab_lock(name);
                Some(match lock.try_lock() {
                    Some(lock) => lock,
                    None => {
                        drop(table);
                        let lock = lock.lock();
                        table = table_lock.write();
                        lock
                    }
                })
            };
            raw::remove_named_tab(name);
        }
        table
    }

    /// `save_owned_table(c_p, tb)`: under `c_p`'s ERTS_PROC_LOCK_STATUS, take a table
    /// reference for its owner list and link `tb` last into the circular list in its
    /// `ERTS_PSD_ETS_OWNED_TABLES` slot.
    // Port of erts/emulator/beam/erl_db.c (save_owned_table), OTP-29.1.1.
    pub(crate) fn save_owned_table(c_p: &crate::Process, tb: &DbTable) {
        let status = c_p.lock_status();
        let psd = owned_tables_psd(c_p);
        let first = crate::raw::ets::owned_table_from_word(erts_psd_get_word(
            psd,
            ERTS_PSD_ETS_OWNED_TABLES,
        ));
        raw::table_inc_refc(tb);
        match first {
            None => {
                tb.common().owned.set_next(Some(tb));
                tb.common().owned.set_prev(Some(tb));
                erts_psd_set_word(
                    psd,
                    ERTS_PSD_ETS_OWNED_TABLES,
                    DbTablePtr::from_ref(tb).address(),
                );
            }
            Some(first) => {
                let first = first.table();
                let last = first
                    .common()
                    .owned
                    .prev()
                    .expect("an owned table list is circular");
                tb.common().owned.set_prev(Some(last));
                tb.common().owned.set_next(Some(first));
                last.common().owned.set_next(Some(tb));
                first.common().owned.set_prev(Some(tb));
            }
        }
        drop(status);
    }

    /// `delete_owned_table(p, tb)`: under `p`'s ERTS_PROC_LOCK_STATUS, unlink `tb` from the
    /// list in its `ERTS_PSD_ETS_OWNED_TABLES` slot, moving the head on when it was first;
    /// then, with the lock released, drop the list's reference (`table_dec_refc(tb, 1)`).
    // Port of erts/emulator/beam/erl_db.c (delete_owned_table), OTP-29.1.1.
    pub(crate) fn delete_owned_table(p: &crate::Process, tb: &DbTable) {
        let status = p.lock_status();
        let psd = owned_tables_psd(p);
        let next = tb
            .common()
            .owned
            .next()
            .expect("an owned table list is circular");
        if std::ptr::eq(next, tb) {
            debug_assert!(
                tb.common()
                    .owned
                    .prev()
                    .is_some_and(|prev| std::ptr::eq(prev, tb))
            );
            let old = erts_psd_set_word(psd, ERTS_PSD_ETS_OWNED_TABLES, 0);
            debug_assert_eq!(old, DbTablePtr::from_ref(tb).address());
        } else {
            let first = erts_psd_get_word(psd, ERTS_PSD_ETS_OWNED_TABLES);
            let prev = tb
                .common()
                .owned
                .prev()
                .expect("an owned table list is circular");
            prev.common().owned.set_next(Some(next));
            next.common().owned.set_prev(Some(prev));
            if first == DbTablePtr::from_ref(tb).address() {
                erts_psd_set_word(
                    psd,
                    ERTS_PSD_ETS_OWNED_TABLES,
                    DbTablePtr::from_ref(next).address(),
                );
            }
        }
        drop(status);
        raw::table_dec_refc(tb, 1);
    }

    /// `GET_OWNED_TABLE` of `erts_db_process_exiting`: the head of `c_p`'s owned-table list,
    /// read under its ERTS_PROC_LOCK_STATUS.
    // Port of erts/emulator/beam/erl_db.c (erts_db_process_exiting: GET_OWNED_TABLE), OTP-29.1.1.
    pub(crate) fn get_owned_table(c_p: &crate::Process) -> Option<DbTablePtr> {
        let status = c_p.lock_status();
        let tb = crate::raw::ets::owned_table_from_word(erts_psd_get_word(
            owned_tables_psd(c_p),
            ERTS_PSD_ETS_OWNED_TABLES,
        ));
        drop(status);
        tb
    }
}

/// `p->psd` for `erts_psd_get`/`erts_psd_set` of `ERTS_PSD_ETS_OWNED_TABLES`.
fn owned_tables_psd(
    p: &crate::Process,
) -> &std::sync::atomic::AtomicPtr<crate::proc_create::raw::ErtsPSD> {
    p.erts_psd(ERTS_PSD_ETS_OWNED_TABLES)
        .expect("VM processes have process-specific data")
}

/// `db_info_print(tb, vpdbip)`: the `=ets` header of one table, then `print_table`.
// Port of erts/emulator/beam/erl_db.c (db_info_print), OTP-29.1.1.
fn db_info_print(tb: &TableReadGuard<'_>, to: &mut impl std::io::Write, show: bool) {
    use crate::erl_printf::{erts_print_term, erts_printf_buf, erts_println};
    erts_printf_buf(to, b"=ets:");
    erts_print_term(to, tb.owner(), -1);
    // `"Slot: %bpu\n", (Uint) tb`: the table's address.
    erts_println!(to, "\nSlot: {}", std::ptr::from_ref(tb.db_table()) as usize);
    tb.print_table(tb.common(), to, show);
}

/// `db_info(to, to_arg, show)`: every live table, for the break handler and the crash dump.
// Port of erts/emulator/beam/erl_db.c (db_info), OTP-29.1.1.
pub(crate) fn db_info(to: &mut impl std::io::Write, show: bool) {
    erts_db_foreach_table(true, |tb| {
        tb.with_blocked_view(|tb| db_info_print(tb, to, show));
    });
}

#[cfg(test)]
mod lookup_state_tests {
    use super::*;

    /// The one that frees a deleted table walks and frees its rows without a lock and without
    /// waiting for lookups, so a late first lookup of a scheduler may not begin.
    #[test]
    fn a_deleted_table_is_not_shared_with_lookups() {
        crate::nif_test_support::run_on_normal_scheduler(|| {
            for deleted in [false, true] {
                let options = TableOptions {
                    name: arinsal_term::atoms::TRUE,
                    named_table: false,
                    table_type: TableType::Set,
                    keypos: 1,
                    protection: Protection::Public,
                    owner: Term::NIL,
                    read_concurrency: false,
                    write_concurrency: WriteConcurrency::Disabled,
                    decentralized_counters: false,
                    compressed: false,
                };
                let table = std::mem::ManuallyDrop::new(NewTable::new(options, [0, 1, 2]));
                let table = table.0.table();
                if deleted {
                    table.common().hide_from_lookups();
                }
                table.share_lookups();
                let lookups = table.common().lookups.load(AtomicOrdering::Relaxed);
                assert_eq!(lookups == LOOKUPS_NONE, deleted);
            }
        });
    }
}

#[cfg(test)]
mod stored_size_tests {
    use super::*;

    /// A compressed object without compressed elements is copied out with the size of its
    /// stored tuple. A zero size under-reserves the destination heap and the copy overruns it.
    #[test]
    fn compressed_object_copy_out_reserves_stored_size() {
        crate::nif_test_support::run_on_normal_scheduler(|| {
            let mut source = VecHeap::new();
            let object = TermBuilder::new(&mut source).tuple(&[
                Term::small(0).unwrap(),
                Term::small(7).unwrap(),
                Term::small(1).unwrap(),
            ]);
            let stored = StoredTerm::copy_for_table::<()>(None, object, true, 2);
            let mut out = VecHeap::new();
            let copy = stored.copy_out(2, 0, &mut out).unwrap();
            assert_eq!(out.used_words(), arinsal_term::size_object(copy));
        });
    }

    /// A source term may point into the DbTerm being overwritten. Keep that block readable until
    /// the replacement has been fully copied, as `db_finalize_resize` does.
    #[test]
    fn overwrite_from_input_reads_its_own_block() {
        crate::nif_test_support::run_on_normal_scheduler(|| {
            let mut source = VecHeap::new();
            let list = {
                let mut builder = TermBuilder::new(&mut source);
                let items: Vec<Term> = (0..40).map(|i| Term::small(i).unwrap()).collect();
                builder.list_from_slice(&items)
            };
            let object = TermBuilder::new(&mut source).tuple2(Term::small(1).unwrap(), list);
            let mut stored = StoredTerm::copy_for_table::<()>(None, object, false, 1);
            let expected = arinsal_term::size_object(object);
            let own = stored.term();
            let replacement = StoredTerm::copy_for_table(None, own, false, 1);
            stored.replace_row(replacement);
            let mut out = VecHeap::new();
            let copy = stored.copy_out(1, 0, &mut out).unwrap();
            assert_eq!(arinsal_term::size_object(copy), expected);
            assert!(arinsal_term::exact_eq(copy, object));
        });
    }

    /// `copy_shallow` of a stored block equals the structural copy for every term kind,
    /// including those whose owners it links into the destination (reference-counted binaries).
    #[test]
    fn shallow_copy_out_matches_structural_copy() {
        crate::nif_test_support::run_on_normal_scheduler(|| {
            use arinsal_term::{ExportEntry, FunEntry};
            use std::sync::Arc;
            let module = global_atoms().intern("erlang").unwrap();
            let function = global_atoms().intern("length").unwrap();
            let fun_entry = Arc::new(FunEntry {
                dispatch_target: Default::default(),
                pend_purge_address: Default::default(),
                module,
                arity: 1,
                index: 3,
                uniq: [7; 16],
                old_uniq: 9,
                old_index: 2,
            });
            let key = Term::small(1).unwrap();
            let mut source = VecHeap::new();
            let mut cases: Vec<(&str, Term, bool)> = Vec::new();
            macro_rules! object {
                ($name:expr, $shallow:expr, |$b:ident| $element:expr) => {{
                    let element = {
                        let mut $b = TermBuilder::new(&mut source);
                        $element
                    };
                    let object = TermBuilder::new(&mut source).tuple2(key, element);
                    cases.push(($name, object, $shallow));
                }};
            }
            object!("immediates", true, |b| b
                .tuple2(Term::small(7).unwrap(), Term::NIL));
            object!("list", true, |b| b.list_from_slice(&[
                Term::small(1).unwrap(),
                Term::small(2).unwrap()
            ]));
            object!("float", true, |b| b.float(1.5));
            object!("bignum", true, |b| b.int_from_i128(1 << 100));
            object!("heap binary", true, |b| b.binary(b"abc"));
            object!("refc binary", true, |b| b.binary(&[7u8; 200]));
            object!("ordinary reference", true, |b| b.local_ref([1, 2, 3]));
            object!("flatmap", true, |b| {
                let inner = b.tuple(&[Term::small(5).unwrap()]);
                b.flatmap_from_pairs(&[(Term::small(1).unwrap(), inner)])
                    .unwrap()
            });
            object!("nested", true, |b| {
                let inner = b.tuple2(Term::small(5).unwrap(), Term::NIL);
                let list = b.list_from_slice(&[inner, Term::small(9).unwrap()]);
                b.tuple2(list, inner)
            });
            object!("empty tuple", true, |b| b.tuple(&[]));
            object!("local fun", true, |b| b
                .local_fun(&fun_entry, &[Term::small(42).unwrap()]));
            object!("export fun", true, |b| {
                b.export_fun(Arc::new(ExportEntry::new(module, function, 1)))
            });
            for (name, object, shallow) in cases {
                let stored = StoredTerm::copy_for_table::<()>(None, object, false, 1);
                similar_asserts::assert_eq!(
                    arinsal_term::shallow_copyable(stored.term(), stored.words()),
                    shallow,
                    "{name}: self-contained row"
                );
                let mut out = VecHeap::new();
                let copy = stored.copy_out(1, 0, &mut out).unwrap();
                assert_eq!(
                    arinsal_term::to_owned(copy).unwrap(),
                    arinsal_term::to_owned(object).unwrap(),
                    "{name}"
                );
                assert!(exact_eq(copy, object), "{name}: exact equality");
                if shallow {
                    let mut reserved = VecHeap::new();
                    stored.copy_out(1, 0, &mut reserved).unwrap();
                    assert_eq!(
                        reserved.used_words(),
                        stored.term_size_words(),
                        "{name}: reserved words"
                    );
                }
            }
        });
    }

    #[test]
    fn dbterm_layout_matches_erts_word_sizes() {
        use std::mem::size_of;
        crate::nif_test_support::start_nif_test_scheduler();
        similar_asserts::assert_eq!(size_of::<StoredTerm>(), 16);
        similar_asserts::assert_eq!(size_of::<HashPrefix>(), 16);
        similar_asserts::assert_eq!(size_of::<TreePrefix>(), 24);
        similar_asserts::assert_eq!(size_of::<dbterm::Node<HashPrefix>>(), 32);
        similar_asserts::assert_eq!(size_of::<dbterm::Node<TreePrefix>>(), 40);
        similar_asserts::assert_eq!(size_of::<Option<HashDbTerm>>(), 8);
        similar_asserts::assert_eq!(size_of::<Option<TreeDbTerm>>(), 8);

        let mut prefix = <HashPrefix as dbterm::Prefix>::empty();
        similar_asserts::assert_eq!(prefix.hvalue(), 0);
        assert!(!prefix.pseudo_deleted());
        prefix.set_hvalue((1u64 << 63) - 1);
        prefix.set_pseudo_deleted(true);
        similar_asserts::assert_eq!(prefix.hvalue(), (1u64 << 63) - 1);
        assert!(prefix.pseudo_deleted());
        prefix.set_pseudo_deleted(false);
        similar_asserts::assert_eq!(prefix.hvalue(), (1u64 << 63) - 1);
        assert!(!prefix.pseudo_deleted());

        // erl_alloc.c::reply_alloc_info samples active allocator instances on their owner.
        // Scheduler 1 is the only owner in the standalone test scheduler.
        let [before, after_hash, after_tree, after_drop] =
            crate::nif_test_support::run_on_normal_scheduler(|| {
                let mut heap = VecHeap::new();
                let pair = TermBuilder::new(&mut heap)
                    .tuple2(Term::small(1).unwrap(), Term::small(2).unwrap());
                let before = arinsal_alloc::typed::ets_allocation_bytes();
                let hash_row = StoredTerm::copy_for_table::<HashPrefix>(None, pair, false, 1);
                let after_hash = arinsal_alloc::typed::ets_allocation_bytes();
                let tree_row = StoredTerm::copy_for_table::<TreePrefix>(None, pair, false, 1);
                let after_tree = arinsal_alloc::typed::ets_allocation_bytes();
                drop((hash_row, tree_row));
                let after_drop = arinsal_alloc::typed::ets_allocation_bytes();
                [before, after_hash, after_tree, after_drop]
            });
        similar_asserts::assert_eq!(after_hash - before, 64);
        similar_asserts::assert_eq!(after_tree - after_hash, 72);
        similar_asserts::assert_eq!(after_drop, before);
    }
}
