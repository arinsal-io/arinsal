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
pub(in crate::db) use dbterm::{
    DbTerm, DbUpdateHandle, HashDbTerm, HashPrefix, Prefix, StoredTerm, TreeDbTerm,
};
use dbterm::{HASH_DBTERM_OFFSET, TREE_DBTERM_OFFSET};
use flxctr::FlxCtr;
use tree::{Node, TreeRoot};
pub use tree_select::{
    SavedKey, ScanPosition, TREE_SELECT_ITERATIONS, TreeModifyEnd, TreeScanEnd, past_end_condition,
};

use arinsal_arith::{ArithError, big};
use arinsal_erts_process::{ErtsSchedulerData, erl_time_sup};
use arinsal_term::{
    Atom, HeapAlloc, HeapReservation, Identity, MagicBin, ProcessHeapHandle, Term, TermBuilder,
    TermError, TermKind, VecHeap, atoms, cmp, cons_at, copy_term, exact_eq, global_atoms,
    neg_bignum_prefix_at, pos_bignum_prefix_at, term_sequence, tuple2_at, tuple3_at,
};
use raw::update_counter_record;
use std::cell::{Cell, UnsafeCell};
use std::collections::HashMap;
use std::ptr::NonNull;
use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};

use hash::{HashStorage, SourceInsertOptions, ets_hash};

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
    fn from_magic(magic: MagicBin) -> Self {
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
    pub fn term_table(term: Term) -> Result<NonNull<DbTable>, EtsError> {
        term.with_magic_payload::<TableReference, _>(|reference| {
            reference.table.pointer().ok_or(EtsError::NoTable)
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
    pub fn table_pointer(&self) -> Option<NonNull<DbTable>> {
        self.0.table_pointer()
    }
}

/// A `DbTable *` that does not count a reference of its own: the table `ets_new_2` allocated,
/// the owner-list head (`ERTS_PSD_ETS_OWNED_TABLES`), a deletion in progress, or a scheduled
/// list removal. The table's `common.refc` held by its creator, list or deletion keeps it
/// allocated; `schedule_free_dbtable` frees it after the last one is dropped.
// Port of erts/emulator/beam/erl_db.c (`save_owned_table`, `delete_owned_table`), OTP-29.1.1.
#[derive(Clone, Copy)]
pub struct OwnedTable(NonNull<DbTable>);

impl OwnedTable {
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

/// Heir data held until the VM transfers a table on owner death.
#[derive(Clone, Copy, Debug)]
pub struct Heir {
    /// Recipient process identifier.
    pub pid: Term,
    /// Data copied by the VM when ownership changes.
    pub data: Term,
    /// `{heir, Pid, Data}` sends `'ETS-TRANSFER'`; `{heir, Pid}` keeps erts'
    /// non-value heir data and transfers silently (erl_db.c, :4919-4929).
    pub transfer: bool,
    /// Creation order of the heir process when it was set, so a reused pid does not
    /// inherit (erl_db.c, heir_started_interval).
    pub started_interval: u64,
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
    /// Heir, if present.
    pub heir: Option<Heir>,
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
    fn normalize_erts_lock_flags(&mut self) -> Result<(), EtsError> {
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

/// Core table metadata for the VM's `ets:info` conversion.
#[derive(Clone, Copy, Debug)]
pub struct TableInfo {
    /// OTP-compatible reported object count.
    pub size: usize,
    /// Number of distinct keys.
    pub key_count: usize,
    /// Number of active fixations.
    pub fixed: usize,
    /// Creation options, including owner and heir.
    pub options: TableOptions,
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
            TermError::BadArg | TermError::Unsupported(_) => Self::BadArg,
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

/// Release the block of a `db_store_term` that failed after it was allocated.
#[cold]
#[inline(never)]
fn free_failed_store<P>(counters: Option<&FlxCtr>, fresh: &mut Option<DbTerm<P>>) {
    if let (Some(counters), Some(block)) = (counters, fresh.take()) {
        dbterm::db_free_term(counters, block);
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
    ) -> Result<DbTerm<P>, EtsError> {
        let mut fresh = None;
        Self::store_term(counters, None, &mut fresh, term, compressed, keypos)?;
        Ok(fresh.expect("new DbTerm"))
    }

    /// `db_store_term(tb, old, ..)`: the old block is reallocated in place and the table counter
    /// follows by `erts_db_realloc`.
    fn replace_from_input<P: Prefix>(
        counters: &FlxCtr,
        old: &mut DbTerm<P>,
        term: Term,
        compressed: bool,
        keypos: usize,
    ) -> Result<(), EtsError> {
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
    ) -> Result<(), EtsError> {
        let result = if compressed {
            let expanded_words = arinsal_term::size_object(term);
            dbterm::store_term_comp(old, fresh, term, keypos, expanded_words, counters)
        } else {
            dbterm::store_term(old, fresh, term, counters)
        };
        result.inspect_err(|_| free_failed_store(counters, fresh))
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
        // SAFETY: this object retains the heap containing its tuple.
        unsafe { self.term().tuple_ref() }.and_then(|tuple| tuple.get(index))
    }

    // Port of erts/emulator/beam/erl_db_util.c (db_copy_element_from_ets), OTP-29.1.1.
    pub(in crate::db) fn copy_element_out<H: HeapAlloc>(
        &self,
        index: usize,
        offset: usize,
        dst: &mut H,
    ) -> Result<Term, EtsError> {
        let tuple =
            arinsal_term::raw::Tuple::try_from(self.term()).map_err(|_| EtsError::BadArg)?;
        let element = tuple.get(index).ok_or(EtsError::BadArg)?;
        if self.is_compressed() {
            if self.is_encoded_element(index) {
                let size = self.decoded_element_words(index, offset)?;
                return self.decode_element(index, offset, &mut HeapReservation::new(dst, size));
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
        )?)
    }

    /// `HAlloc(p, size)` followed by `db_copy_object_from_ets` on the block.
    // Port of erts/emulator/beam/erl_db_util.h (db_copy_object_from_ets), OTP-29.1.1.
    fn copy_out<H: HeapAlloc>(
        &self,
        keypos: usize,
        offset: usize,
        dst: &mut H,
    ) -> Result<Term, EtsError> {
        let mut hp = dst.alloc_halloc(self.alloc_words());
        self.db_copy_object_from_ets(keypos, offset, &mut hp, dst)
    }

    // Port of erts/emulator/beam/erl_db_util.h (db_copy_object_from_ets), OTP-29.1.1.
    #[inline(always)]
    fn db_copy_object_from_ets<H: HeapAlloc>(
        &self,
        keypos: usize,
        offset: usize,
        hpp: &mut *mut u64,
        dst: &mut H,
    ) -> Result<Term, EtsError> {
        if self.is_compressed() {
            return self.copy_from_comp(keypos, offset, hpp, dst);
        }
        Ok(arinsal_term::raw::copy_shallow_x(
            self.term(),
            self.words(),
            hpp,
            dst,
        )?)
    }

    // Port of erts/emulator/beam/erl_db_util.h (db_copy_object_from_ets), OTP-29.1.1.
    fn copy_uncompressed<H: HeapAlloc>(&self, dst: &mut H) -> Result<Term, EtsError> {
        Ok(arinsal_term::copy_shallow(self.term(), self.words(), dst)?)
    }

    /// One object as a one-element list.
    // Port of erts/emulator/beam/erl_db_tree.c (db_get_tree_common), OTP-29.1.1.
    #[inline(always)]
    fn copy_cons<H: HeapAlloc>(
        &self,
        keypos: usize,
        offset: usize,
        dst: &mut H,
    ) -> Result<Term, EtsError> {
        let size = self.alloc_words() + 2;
        let start = dst.alloc_halloc(size);
        let hend = start.wrapping_add(size);
        let mut hp = start;
        match self.db_copy_object_from_ets(keypos, offset, &mut hp, dst) {
            Ok(copy) => {
                let list = arinsal_term::cons_at(hp, copy, Term::NIL);
                dst.release_halloc_tail(hend, hp.wrapping_add(2));
                Ok(list)
            }
            Err(error) => {
                dst.release_halloc_tail(hend, start);
                Err(error)
            }
        }
    }

    pub(in crate::db) fn refc_binaries<H: HeapAlloc>(
        &self,
        dst: &mut H,
    ) -> Result<Vec<Term>, EtsError> {
        // Port of erts/emulator/beam/erl_bif_info.c (`erts_bld_bin_list`),
        // OTP-29.1.1: report each BinRef from this DbTerm's first_oh chain.
        let mut terms = Vec::new();
        self.for_each_binary(|address, size, refc| {
            let mut builder = TermBuilder::new(dst);
            let address = builder.int_from_i128(address as i128);
            let size = builder.int_from_i128(size as i128);
            let refc = builder.int_from_i128(refc as i128);
            terms.push(builder.tuple(&[address, size, refc]));
        });
        Ok(terms.into_iter().collect::<Result<_, _>>()?)
    }

    /// Run a match operation while a compressed row's decoded tuple is resident in `temp_alloc`.
    // Port of `db_alloc_tmp_uncompressed` / `db_free_tmp_uncompressed` in erl_db_util.c,
    // OTP-29.1.1: keep the independent temporary tuple and its off-heap chain alive through
    // matching, then release both before advancing to the next row.
    fn with_term_for_filter<R>(
        &self,
        keypos: usize,
        offset: usize,
        run: impl FnOnce(Term, Option<&StoredTerm>) -> Result<R, EtsError>,
    ) -> Result<R, EtsError> {
        if !self.is_compressed() {
            return run(self.term(), Some(self));
        }
        let temporary = dbterm::TmpDbTerm::new(self, keypos, offset)?;
        run(temporary.dbterm().term(), None)
    }
}

fn key_of(object: Term, keypos: usize) -> Result<Term, EtsError> {
    // SAFETY: the caller holds the source heap live throughout this call.
    let tuple = unsafe { object.tuple_ref() }.ok_or(EtsError::BadArg)?;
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
fn update_element_record<P: Prefix>(
    (object, handle): (&mut DbTerm<P>, &mut DbUpdateHandle),
    updates: Term,
    tb: &DbTable,
) -> Result<(), EtsError> {
    use arinsal_term::raw::{Cons, Tuple};

    let mut cell = [0; 2];
    let updates = if Tuple::try_from(updates).is_ok() {
        cons_at(cell.as_mut_ptr(), updates, Term::NIL)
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

// Port of erts/emulator/beam/erl_db_catree.c (db_lookup_dbterm_catree, db_finalize_dbterm_catree).
fn update_element_catree<H: HeapAlloc>(
    tree: &CATree,
    counters: &flxctr::FlxCtr,
    key: Term,
    updates: Term,
    default: Option<Term>,
    tb: &DbTable,
    heap: &mut H,
) -> Result<bool, EtsError> {
    let progress = arinsal_thr_progress::erts_thr_progress_unmanaged_delay();
    let Some(mut handle) = tree.db_lookup_dbterm(counters, key, default, tb, &progress, heap)?
    else {
        return Ok(false);
    };
    let result = update_element_record(handle.record(), updates, tb);
    tree.db_finalize_dbterm(counters, handle, result.is_ok(), tb, &progress)
        .and(result)
        .map(|()| true)
}

// Port of erts/emulator/beam/erl_db.c (do_update_counter) and erl_db_catree.c
// (db_lookup_dbterm_catree, db_finalize_dbterm_catree), OTP-29.1.1.
#[allow(clippy::too_many_arguments)]
fn update_counter_catree<H: HeapAlloc>(
    tree: &CATree,
    counters: &flxctr::FlxCtr,
    key: Term,
    operations: Term,
    return_list: bool,
    default: Option<Term>,
    tb: &DbTable,
    heap: &mut H,
) -> Result<Term, EtsError> {
    let progress = arinsal_thr_progress::erts_thr_progress_unmanaged_delay();
    let mut handle = tree
        .db_lookup_dbterm(counters, key, default, tb, &progress, heap)?
        .ok_or(EtsError::BadArgCause(arinsal_term::atoms::BADKEY))?;
    let result = update_counter_record(handle.record(), tb, operations, return_list, heap);
    tree.db_finalize_dbterm(counters, handle, result.is_ok(), tb, &progress)
        .and(result)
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
            Self::Tree(StoredTerm::copy_for_table(None, term, compressed, keypos)?)
        } else {
            Self::Hash(StoredTerm::copy_for_table(None, term, compressed, keypos)?)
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

struct FixationState {
    time: FixationTime,
    fixing_procs: raw::FixingProcs,
}

// Port of erts/emulator/beam/erl_db_util.h (DbTableCommon.time), OTP-29.1.1.
#[repr(C)]
struct FixationTime {
    monotonic: i64,
    offset: i64,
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

    fn is_fixed(&self) -> bool {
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

    /// The heir and the process creation interval stored by `set_heir`.
    pub fn heir(&self) -> Option<Heir> {
        let common = self.common();
        let pid = common.heir.get();
        if pid.is_non_value() {
            return None;
        }
        let data = self.heir_data().term();
        Some(Heir {
            pid,
            data,
            transfer: !data.is_non_value(),
            started_interval: common.heir_started_interval.get(),
        })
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

    /// The one-based, immutable key position.
    #[inline]
    pub fn keypos(&self) -> usize {
        self.db_table().keypos()
    }

    fn options(&self) -> TableOptions {
        TableOptions {
            name: self.common().the_name(),
            named_table: self.db_table().is_named(),
            table_type: self.table_type(),
            keypos: self.keypos(),
            protection: self.protection(),
            owner: self.owner(),
            heir: self.heir(),
            read_concurrency: self.read_concurrency(),
            write_concurrency: self.write_concurrency(),
            decentralized_counters: self.counters().is_decentralized(),
            compressed: self.db_table().is_compressed(),
        }
    }

    /// OTP-compatible object count, including hash counter wrap behavior.
    pub fn len(&self) -> usize {
        let tb = self.db_table();
        if tb.is_tree_table() {
            TreeRoot::count(&self.common().counters)
        } else if tb.is_catree_table() {
            self.catree().count(&self.common().counters)
        } else {
            // An unsigned view of the signed counter: erts reads it as Uint, so a counter pushed
            // below zero by pseudo-deleted siblings (db_take_hash) wraps.
            self.common().counters.read_approx(NITEMS_COUNTER_ID) as usize
        }
    }

    /// Whether the table has no objects.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Set the CA-tree test split mode for one ETS table.
    pub fn debug_force_split(&self, on: bool) -> bool {
        if self.db_table().is_catree_table() {
            self.catree().force_split(&self.common().counters, on);
            true
        } else {
            false
        }
    }

    /// Set the CA-tree randomized split/join test mode for one ETS table.
    pub fn debug_random_split_join(&self, on: bool) -> bool {
        if self.db_table().is_catree_table() {
            self.catree().debug_random_split_join(on);
            true
        } else {
            false
        }
    }

    /// Return core table metadata. The VM adds memory and scheduler details.
    pub fn info(&self) -> TableInfo {
        let tb = self.db_table();
        let key_count = if tb.is_tree_table() {
            TreeRoot::count(&self.common().counters)
        } else if tb.is_catree_table() {
            self.catree().count(&self.common().counters)
        } else {
            self.hash().key_count(self.keypos())
        };
        TableInfo {
            size: self.len(),
            key_count,
            fixed: self.fixed_count(),
            options: self.options(),
        }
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

    /// Return one `ets:info/2` value. `node` comes from the owning VM.
    pub fn info_item<H: HeapAlloc>(
        &self,
        common: &DbTableCommon,
        key: Atom,
        node: Term,
        dst: &mut H,
    ) -> Result<Term, EtsError> {
        self.info_item_with_counters(common, key, node, dst, None)
    }

    /// `table_info` of `erl_db.c`, with `size` and `memory` taken from a counter snapshot
    /// (`ets_info_1/2` read them from `erts_flxctr_snapshot`, not from the table).
    pub fn info_item_with_counters<H: HeapAlloc>(
        &self,
        common: &DbTableCommon,
        key: Atom,
        node: Term,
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
            atoms::HEIR => match self.heir() {
                Some(heir) => Ok(copy_term(heir.pid, dst)),
                None => Ok(Term::atom(atoms::NONE)),
            },
            atoms::SIZE => match counters {
                Some(counters) => int_term(counters.size as usize, dst),
                None => int_term(self.len(), dst),
            },
            atoms::MEMORY => match counters {
                Some(counters) => {
                    int_term(memory_words_of(counters.memory_bytes).max(0) as usize, dst)
                }
                None => int_term(self.memory_words(), dst),
            },
            atoms::NODE => Ok(copy_term(node, dst)),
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
                        .tuple(&[Term::atom(atoms::DEBUG_HASH_FIXED_NUMBER_OF_LOCKS), count])?
                }
            }),
            atoms::DECENTRALIZED_COUNTERS => Ok(bool_term(self.counters().is_decentralized())),
            atoms::COMPRESSED => Ok(bool_term(self.db_table().is_compressed())),
            // `db_print` (print_table) is not ported: `ets:info(T, data)` fails.
            atoms::DATA => Err(EtsError::BadArg),
            // `ERTS_IS_ATOM_STR("fixed", What)` and friends: erts has no `am_*` for the
            // debug items and compares the atom text.
            _ => match global_atoms().text(key) {
                Some("fixed") => Ok(bool_term(self.is_fixed())),
                Some("safe_fixed") => Ok(self.fixation_info(common, false, dst)),
                Some("safe_fixed_monotonic_time") => Ok(self.fixation_info(common, true, dst)),
                Some("stats") => self.stats_term(dst),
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
            let hp = dst.alloc_halloc_with_extra(5, 100);
            let entry = tuple2_at(hp, pid, Term::make_small(count as i64));
            processes = cons_at(hp.wrapping_add(3), entry, processes);
        });

        let (hp, time) = if monotonic {
            let time = state.time.monotonic + erl_time_sup::MONOTONIC_TIME_START_EXTERNAL;
            if let Some(small) = Term::small(time) {
                (dst.alloc_halloc(3), small)
            } else {
                let hp = dst.alloc_halloc(5);
                let digits = [time.unsigned_abs()];
                let big = if time < 0 {
                    neg_bignum_prefix_at(hp, 1, digits)
                } else {
                    pos_bignum_prefix_at(hp, 1, digits)
                };
                (hp.wrapping_add(2), big)
            }
        } else {
            // Port of erts/emulator/beam/erl_time_sup.c (make_timestamp_value), OTP-29.1.1.
            let micros = (state.time.monotonic + state.time.offset) / 1_000;
            let seconds = micros / 1_000_000;
            let mega = micros / 1_000_000_000_000;
            let hp = dst.alloc_halloc(7);
            let timestamp = tuple3_at(
                hp,
                Term::make_small(mega),
                Term::make_small(seconds - mega * 1_000_000),
                Term::make_small(micros - seconds * 1_000_000),
            );
            (hp.wrapping_add(4), timestamp)
        };
        tuple2_at(hp, time, processes)
    }

    /// The `ets:info/1` property list with `size` and `memory` from a counter snapshot.
    pub fn info_list_with_counters<H: HeapAlloc>(
        &self,
        common: &DbTableCommon,
        node: Term,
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
            let value = self.info_item_with_counters(common, name, node, dst, counters)?;
            items.push(TermBuilder::new(dst).tuple(&[Term::atom(name), value])?);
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
                Ok(TermBuilder::new(dst).tuple(&[routes, bases, depth])?)
            }
        } else {
            {
                let storage = self.hash();
                let (lengths, kept_items) = storage.chain_lengths();
                let sum: usize = lengths.iter().sum();
                let square_sum: usize = lengths.iter().map(|length| length * length).sum();
                // db_calc_stats_hash stores these moments as C floats, then
                // erts widens them to Erlang floats. The inner chain deviation
                // is float arithmetic; the expected deviation is double sqrt
                // rounded back through float. Port of erl_db_hash.c, OTP-29.1.1.
                let nactive = storage.nactive() as f32;
                let average_f = sum as f32 / nactive;
                let deviation = ((square_sum as f32 - average_f * sum as f32) / nactive) as f64;
                let expected_f = (f64::from(average_f) * (1.0 - 1.0 / f64::from(nactive))).sqrt();
                let average = f64::from(average_f);
                let standard = f64::from(deviation.sqrt() as f32);
                let expected = f64::from(expected_f as f32);
                let mut builder = TermBuilder::new(dst);
                let avg = builder.float(average);
                let standard = builder.float(standard);
                let expected = builder.float(expected);
                // nlocks is 1 without fine locking and DB_HASH_LOCK_CNT (64) when
                // write_concurrency is true or auto. Port of erl_db_hash.c
                // (db_create_hash) and erl_db_hash.h:54, OTP-29.1.1.
                // Chain moments use db_calc_stats_hash's formula over these buckets.
                // Placement can diverge from erts; that numeric gap is D2-style.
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
                    Term::small(*lengths.iter().min().unwrap_or(&0) as i64).unwrap(),
                    Term::small(*lengths.iter().max().unwrap_or(&0) as i64).unwrap(),
                    Term::small(kept_items as i64).unwrap(),
                    Term::small(locks).unwrap(),
                ])?)
            }
        }
    }

    fn source_insert_options(&self, new_only: bool) -> SourceInsertOptions {
        SourceInsertOptions {
            table_type: self.table_type(),
            keypos: self.keypos(),
            compressed: self.db_table().is_compressed(),
            new_only,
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
    pub fn check_object(keypos: usize, object: Term) -> Result<(), EtsError> {
        key_of(object, keypos).map(|_| ())
    }
}

impl TableReadGuard<'_> {
    fn hash_resize_state(&self) -> Option<&AtomicUsize> {
        (self.common().r#type & DB_FINE_LOCKED_AUTO != 0)
            .then(|| self.db_table().hash_suffix())
            .flatten()
            .map(|hash| &hash.lock_array_resize_state)
    }
}

impl TableReadGuard<'_> {
    /// Look up the key in an object without copying the object into table storage.
    pub fn member_object(&self, object: Term) -> Result<bool, EtsError> {
        let key = key_of(object, self.keypos())?;
        Ok((self.common().meth.db_member)(self, key))
    }
}

impl TableReadGuard<'_> {
    /// Apply counter operations under the hash stripe or CA-tree base lock.
    pub fn update_counter_ops_shared<H: HeapAlloc>(
        &self,
        key: Term,
        operations: Term,
        return_list: bool,
        default: Option<Term>,
        dst: &mut H,
    ) -> Result<Term, EtsError> {
        let tb = self.db_table();
        if self.table_type() == TableType::OrderedSet {
            return update_counter_catree(
                self.catree(),
                &self.common().counters,
                key,
                operations,
                return_list,
                default,
                tb,
                dst,
            );
        }
        if self.table_type() != TableType::Set {
            return Err(EtsError::BadArgCause(arinsal_term::atoms::TABLE_TYPE));
        }
        let storage = self.hash();
        let mut lck = None;
        let resize_state = self.hash_resize_state();
        let (result, finalized) = {
            let Some(mut handle) = storage.db_lookup_dbterm_shared(
                &self.common().counters,
                &mut lck,
                key,
                default,
                tb,
                (&self.common().fix_count, resize_state),
                dst,
            )?
            else {
                return Err(EtsError::BadArgCause(arinsal_term::atoms::BADKEY));
            };
            let result = update_counter_record(handle.record(), tb, operations, return_list, dst);
            let (status, finalized) = handle.finalize(result.is_ok(), tb);
            (status.and(result), finalized)
        };
        drop(lck);
        storage.db_finalize_dbterm_shared(
            &self.common().counters,
            finalized,
            &self.common().fix_count,
            resize_state,
        );
        result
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
        (self.common().r#type & DB_FINE_LOCKED_AUTO != 0)
            .then(|| self.db_table().hash_suffix())
            .flatten()
            .map(|hash| &hash.lock_array_resize_state)
    }

    /// Continue releasing the table's backend, without recreating it.
    // Port of erts/emulator/beam/erl_db.c (free_table_continue), OTP-29.1.1.
    pub fn free_table_continue(&mut self, reds: &mut isize) {
        (self.common().meth.db_free_table_continue)(self, reds)
    }

    /// Continue releasing objects, recreating the backend before restoring access.
    // Port of erts/emulator/beam/erl_db.c (delete_all_objects_continue), OTP-29.1.1.
    pub fn delete_all_objects_continue(&mut self, reds: &mut isize) {
        (self.common().meth.db_delete_all_objects)(self, reds, None)
    }
}

impl TableWriteGuard<'_> {
    /// Replace the table access and heir settings used by `ets:setopts/2`.
    ///
    /// Port of erts/emulator/beam/erl_db.c (`ets_setopts_2`), OTP-29.1.1.
    pub fn set_access_options(
        &mut self,
        protection: Option<Protection>,
        heir: Option<Option<Heir>>,
    ) -> Result<(), EtsError> {
        let common = self.common();
        if let Some(heir) = heir {
            let data = heir
                .filter(|heir| heir.transfer)
                .map_or(Term::NON_VALUE, |heir| heir.data);
            // `free_heir_data` then `set_heir`, which allocates the wrapped data with
            // `erts_db_alloc(ERTS_ALC_T_DB_HEIR_DATA, tb, ..)`.
            let data = dbterm::HeirData::new(self.counters(), data)?;
            common.heir_data.replace(data).free(self.counters());
            common
                .heir
                .set(heir.map_or(Term::NON_VALUE, |heir| heir.pid));
            common
                .heir_started_interval
                .set(heir.map_or(0, |heir| heir.started_interval));
        }
        if let Some(protection) = protection {
            common
                .status
                .set((common.status.get() & !DB_PROTECTION) | protection.status_bits());
        }
        Ok(())
    }
}

impl TableReadGuard<'_> {}

impl TableReadGuard<'_> {
    /// Fix one process node under the table read lock. Returns whether it added a process node.
    // Port of erts/emulator/beam/erl_db.c (`fix_table_locked`), OTP-29.1.1.
    pub fn fix_table_locked(
        &self,
        common: &DbTableCommon,
        pid: Term,
        esdp: &ErtsSchedulerData,
        process: &mut raw::ProcessFixations,
    ) -> Result<bool, EtsError> {
        if !matches!(pid.identity(), Some(Identity::Pid { .. })) {
            return Err(EtsError::BadArg);
        }
        let mut state = common.lock_fixation();
        self.common().fix_count.fetch_add(1, AtomicOrdering::AcqRel);
        if state.fixing_procs.is_empty() {
            state.time.monotonic = erl_time_sup::erts_get_monotonic_time(esdp) as i64;
            state.time.offset = erl_time_sup::time_offset_raw_nanos()
                .expect("the ETS fixation clock has a time offset")
                as i64;
        }
        let node = state
            .fixing_procs
            .fix(pid, raw::TableBtid::new(&common.btid), self.counters());
        drop(state);
        if let Some(node) = node {
            process.insert(node);
        }
        Ok(node.is_some())
    }
}

impl TableWriteGuard<'_> {
    /// Unfix one process node while its table write lock and PSD lock are held.
    // Port of erts/emulator/beam/erl_db.c (unfix_table_locked), OTP-29.1.1.
    pub fn unfix_table_write_locked(
        &mut self,
        pid: Term,
        process: &mut raw::ProcessFixations,
    ) -> Result<(), EtsError> {
        let counters = &self.common().counters;
        let common = self.common();
        if self.release_fixation(common, pid, process)? && self.db_table().is_hash_table() {
            let fixed = &common.fix_count;
            self.hash_mut()
                .unfix(counters, || fixed.load(AtomicOrdering::Acquire) != 0);
        }
        Ok(())
    }
}

impl TableReadGuard<'_> {
    /// Release a process fixation under the shared lock of a fine-locked hash table.
    // Port of erts/emulator/beam/erl_db.c (unfix_table_locked), OTP-29.1.1.
    pub fn unfix_table_for_shared(
        &self,
        pid: Term,
        process: &mut raw::ProcessFixations,
    ) -> Result<(), EtsError> {
        if self.release_fixation(self.common(), pid, process)? {
            self.unfix_hash();
        }
        Ok(())
    }
}

impl TableReadGuard<'_> {
    /// Release a fixation at the end of a read BIF, using its existing table lock.
    // Port of erts/emulator/beam/erl_db.c:5194 (unfix_table_locked), OTP-29.1.1.
    pub fn unfix_table_read_locked(
        table: TableReadGuard<'_>,
        pid: Term,
        process: &mut raw::ProcessFixations,
    ) -> Result<(), EtsError> {
        table.release_fixation(table.common(), pid, process)?;
        if !table.db_table().is_hash_table() {
            return Ok(());
        }
        if !table.is_fixed() && table.hash().has_fixed_deletions() {
            if !table.common().is_thread_safe.get() {
                table.unfix_hash();
            } else {
                let mut table = table.unlock_and_write();
                if !table.is_busy() && !table.is_detached() {
                    let fixed = &table.common().fix_count;
                    let counters = &table.common().counters;
                    table
                        .hash_mut()
                        .unfix(counters, || fixed.load(AtomicOrdering::Acquire) != 0);
                }
            }
        }
        Ok(())
    }

    /// Pin the hash buckets for the duration of a fine-locked traversal.
    // Port of erts/emulator/beam/erl_db.c (local_fix_table), OTP-29.1.1.
    pub fn local_fix_hash(&self) {
        self.common().fix_count.fetch_add(1, AtomicOrdering::AcqRel);
    }
}

impl TableReadGuard<'_> {
    /// Release the hash traversal's local fixation before releasing the table lock.
    // Port of erts/emulator/beam/erl_db.c (local_unfix_table), OTP-29.1.1.
    pub fn local_unfix_hash(&self) {
        if self.common().fix_count.fetch_sub(1, AtomicOrdering::AcqRel) == 1 {
            self.unfix_hash();
        }
    }

    fn unfix_hash(&self) {
        if self.db_table().is_hash_table() {
            hash::HashTableWrite::FineLocked(
                self.hash(),
                &self.common().counters,
                self.hash_resize_state(),
            )
            .unfix(|| self.is_fixed());
        }
    }
}

impl TableReadGuard<'_> {
    fn release_fixation(
        &self,
        common: &DbTableCommon,
        pid: Term,
        process: &mut raw::ProcessFixations,
    ) -> Result<bool, EtsError> {
        if !matches!(pid.identity(), Some(Identity::Pid { .. })) {
            return Err(EtsError::BadArg);
        }
        let mut state = common.lock_fixation();
        let node = state.fixing_procs.unfix(pid, &common.fix_count);
        drop(state);
        if let Some(node) = node {
            process.unfix(node);
            erts_db_alc_mem_update(self.counters(), raw::SIZEOF_DB_FIXATION, 0);
        }
        Ok(!self.is_fixed())
    }
}

impl TableWriteGuard<'_> {
    /// Drop the inheritance data before deletion clears the table's identity.
    // Port of erts/emulator/beam/erl_db.c (free_heir_data), OTP-29.1.1.
    pub fn free_heir_data(&mut self) {
        let immediate =
            dbterm::HeirData::new(self.counters(), Term::NON_VALUE).expect("immediate heir data");
        self.common()
            .heir_data
            .replace(immediate)
            .free(self.counters());
        self.common().heir.set(Term::NON_VALUE);
    }

    /// Remove every table-side fixation and visit its process node for cleanup.
    // Port of erts/emulator/beam/erl_db.c (free_fixations_locked), OTP-29.1.1.
    pub fn free_fixations_locked(&mut self, mut visit: impl FnMut(raw::DetachedFixation)) -> usize {
        let mut fixations = std::mem::take(&mut self.fixation_mut().fixing_procs);
        let counters = self.counters();
        let fixed = &self.common().fix_count;
        let mut count = 0;
        fixations.foreach_destroy(fixed, |fixation| {
            erts_db_alc_mem_update(counters, raw::SIZEOF_DB_FIXATION, 0);
            visit(fixation);
            count += 1;
        });
        debug_assert_eq!(fixed.load(AtomicOrdering::Relaxed), 0);
        count
    }

    /// Finish process-exit cleanup after the process PSD node was unlinked.
    // Port of erts/emulator/beam/erl_db.c (`proc_cleanup_fixed_table`), OTP-29.1.1.
    fn release_exit_fixation(&mut self, address: usize) -> usize {
        let counters = &self.common().counters;
        let common = self.common();
        let mut state = common.lock_fixation();
        state.fixing_procs.cleanup_exit(address, &common.fix_count);
        drop(state);
        if !self.is_fixed() && self.db_table().is_hash_table() {
            let fixed_count = &common.fix_count;
            self.hash_mut()
                .unfix(counters, || fixed_count.load(AtomicOrdering::Acquire) != 0);
        }
        erts_db_alc_mem_update(self.counters(), raw::SIZEOF_DB_FIXATION, 0);
        raw::FixingProcs::free_detached(address);
        1
    }
}

impl TableReadGuard<'_> {
    /// Current fixation count.
    pub fn fixation_count(&self) -> usize {
        self.fixed_count()
    }
}

impl TableWriteGuard<'_> {
    /// Apply tuple element replacements to a set object, or to `default` (with the
    /// requested key) when the key is absent. Returns `false` for a missing key without default.
    ///
    /// Port of erts/emulator/beam/erl_db.c (do_update_element), OTP-29.1.1.
    pub fn update_element<H: HeapAlloc>(
        &mut self,
        key: Term,
        updates: Term,
        default: Option<Term>,
        heap: &mut H,
    ) -> Result<bool, EtsError> {
        let counters = &self.common().counters;
        if !matches!(self.table_type(), TableType::Set | TableType::OrderedSet) {
            // DB_ERROR_BADPARAM reaches the plain `BIF_ERROR(p, BADARG)` here.
            return Err(EtsError::BadArg);
        }
        let tb = self.db_table();
        let fixed = &self.common().fix_count;
        if tb.is_hash_table() {
            {
                let storage = self.hash_mut();
                let (result, finalized) = {
                    let Some(mut handle) =
                        storage.db_lookup_dbterm(counters, key, default, tb, fixed, heap)?
                    else {
                        return Ok(false);
                    };
                    let result = update_element_record(handle.record(), updates, tb);
                    let (status, finalized) = handle.finalize(result.is_ok(), tb);
                    (status.and(result), finalized)
                };
                storage.db_finalize_dbterm(counters, finalized, fixed, tb.keypos());
                result.map(|_| true)
            }
        } else if tb.is_tree_table() {
            {
                let Some(mut handle) = self
                    .tree_mut()
                    .db_lookup_dbterm(counters, key, default, tb, heap)?
                else {
                    return Ok(false);
                };
                let result = update_element_record(handle.record(), updates, tb);
                handle
                    .db_finalize_dbterm(result.is_ok(), tb)
                    .and(result)
                    .map(|()| true)
            }
        } else {
            update_element_catree(self.catree(), counters, key, updates, default, tb, heap)
        }
    }
}

impl TableReadGuard<'_> {
    /// Apply tuple element replacements under the hash stripe or CA-tree base lock.
    pub fn update_element_shared<H: HeapAlloc>(
        &self,
        key: Term,
        updates: Term,
        default: Option<Term>,
        heap: &mut H,
    ) -> Result<bool, EtsError> {
        let tb = self.db_table();
        let fixed = &self.common().fix_count;
        match tb.table_type() {
            TableType::Set => {
                let storage = self.hash();
                let mut lck = None;
                let resize_state = self.hash_resize_state();
                let (result, finalized) = {
                    let Some(mut handle) = storage.db_lookup_dbterm_shared(
                        &self.common().counters,
                        &mut lck,
                        key,
                        default,
                        tb,
                        (fixed, resize_state),
                        heap,
                    )?
                    else {
                        return Ok(false);
                    };
                    let result = update_element_record(handle.record(), updates, tb);
                    let (status, finalized) = handle.finalize(result.is_ok(), tb);
                    (status.and(result), finalized)
                };
                drop(lck);
                storage.db_finalize_dbterm_shared(
                    &self.common().counters,
                    finalized,
                    fixed,
                    resize_state,
                );
                result.map(|_| true)
            }
            TableType::OrderedSet if tb.is_catree_table() => update_element_catree(
                self.catree(),
                &self.common().counters,
                key,
                updates,
                default,
                tb,
                heap,
            ),
            _ => Err(EtsError::BadArg),
        }
    }
}

impl TableWriteGuard<'_> {
    /// Atomically apply arbitrary precision counter operations. A `None` entry is a
    /// malformed operation or list tail; it fails without extended error information.
    ///
    /// Port of erts/emulator/beam/erl_db.c (do_update_counter), OTP-29.1.1.
    pub fn update_counter_big<H: HeapAlloc>(
        &mut self,
        key: Term,
        operations: &[Option<BigCounterOp>],
        default: Option<Term>,
        dst: &mut H,
    ) -> Result<smallvec::SmallVec<[Term; 4]>, EtsError> {
        let mut heap = VecHeap::new();
        let mut builder = TermBuilder::new(&mut heap);
        let mut list = Term::NIL;
        for operation in operations.iter().rev() {
            let term = if let Some(op) = operation {
                let position = i64::try_from(op.position)
                    .ok()
                    .and_then(Term::small)
                    .unwrap_or_else(|| Term::small(0).expect("zero is a small integer"));
                match op.threshold {
                    Some((threshold, reset)) => {
                        builder.tuple4(position, op.increment, threshold, reset)
                    }
                    None => builder.tuple2(position, op.increment),
                }
            } else {
                Term::NIL
            };
            list = builder.cons(term, list);
        }
        let result = self.update_counter_ops(key, list, true, default, dst)?;
        Ok(arinsal_term::term_sequence_small(result).expect("counter operations return a list"))
    }

    /// Apply counter operations and build the BIF result before unlocking the record.
    #[inline(always)]
    pub fn update_counter_ops<H: HeapAlloc>(
        &mut self,
        key: Term,
        operations: Term,
        return_list: bool,
        default: Option<Term>,
        dst: &mut H,
    ) -> Result<Term, EtsError> {
        let counters = &self.common().counters;
        let tb = self.db_table();
        if !matches!(tb.table_type(), TableType::Set | TableType::OrderedSet) {
            return Err(EtsError::BadArgCause(arinsal_term::atoms::TABLE_TYPE));
        }
        let fixed = &self.common().fix_count;
        if tb.is_hash_table() {
            {
                let storage = self.hash_mut();
                let (result, finalized) = {
                    let Some(mut handle) =
                        storage.db_lookup_dbterm(counters, key, default, tb, fixed, dst)?
                    else {
                        return Err(EtsError::BadArgCause(arinsal_term::atoms::BADKEY));
                    };
                    let result =
                        update_counter_record(handle.record(), tb, operations, return_list, dst);
                    let (status, finalized) = handle.finalize(result.is_ok(), tb);
                    (status.and(result), finalized)
                };
                storage.db_finalize_dbterm(counters, finalized, fixed, tb.keypos());
                result
            }
        } else if tb.is_tree_table() {
            {
                let mut handle = self
                    .tree_mut()
                    .db_lookup_dbterm(counters, key, default, tb, dst)?
                    .ok_or(EtsError::BadArgCause(arinsal_term::atoms::BADKEY))?;
                let result =
                    update_counter_record(handle.record(), tb, operations, return_list, dst);
                handle.db_finalize_dbterm(result.is_ok(), tb).and(result)
            }
        } else {
            update_counter_catree(
                self.catree(),
                counters,
                key,
                operations,
                return_list,
                default,
                tb,
                dst,
            )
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

impl SharedTable {
    /// Create the tid indirection and publish the fully initialized table pointer.
    // Port of erts/emulator/beam/erl_db.c (`ets_new`, `make_btid`), OTP-29.1.1.
    fn new(
        mut options: TableOptions,
        refn: Option<[u32; 3]>,
    ) -> Result<(Self, OwnedTable), EtsError> {
        if options.keypos == 0 {
            return Err(EtsError::BadArg);
        }
        options.normalize_erts_lock_flags()?;
        // Port of erts/emulator/beam/erl_db.c (make_btid), OTP-29.1.1.
        let magic = MagicBin::create_magic_indirection(
            TableReference {
                table: raw::TablePointer::new(),
            },
            refn,
        );
        let (common, create) = DbTable::ets_new_common(options, magic.clone())?;
        let table = raw::db_alloc_table(common, &create);
        magic
            .downcast_ref::<TableReference>()
            .expect("a table tid magic binary has its indirection payload")
            .table
            .store(Some(table.table()));
        Ok((Self(magic), table))
    }

    fn from_magic(magic: MagicBin) -> Self {
        Self(magic)
    }

    fn clear_table_pointer(&self) {
        self.0
            .downcast_ref::<TableReference>()
            .expect("a table handle has its tid indirection")
            .table
            .store(None);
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
/// The options `ets_new_2` hands to `db_create` besides the common part: erts keeps them in
/// `tb->common.status` and `tb->hash.nlocks` before the call.
pub(in crate::db) struct DbCreate {
    pub(in crate::db) write_concurrency: WriteConcurrency,
    pub(in crate::db) read_concurrency: bool,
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
    let objects = (tb.common().meth.db_get)(tb, key, ret)?;
    TermBuilder::new(ret)
        .tuple(&[key, objects])
        .map_err(|_| EtsError::BadArg)
}

/// The backend operations a table reaches through `tb->common.meth`. Record operations that
/// may change the table take the `db_lock` result, whose kind is `tb->common.is_thread_safe`.
// Port of erts/emulator/beam/erl_db_util.h (DbTableMethod), OTP-29.1.1.
pub(crate) struct DbTableMethod {
    /// Build the backend member in the allocated table.
    pub(in crate::db) db_create:
        fn(&mut std::mem::MaybeUninit<raw::DbTableSuffix>, &DbTableCommon, &DbCreate),
    pub(crate) db_first: DbFirst,
    pub(crate) db_next: DbNext,
    pub(crate) db_last: DbFirst,
    pub(crate) db_prev: DbNext,
    /// Store `obj`; with `key_clash_fail` an existing key leaves the table unchanged and the
    /// result is `false`.
    pub(crate) db_put: fn(&mut TableGuard<'_>, Term, bool) -> Result<bool, EtsError>,
    pub(crate) db_get:
        fn(&TableReadGuard<'_>, Term, &mut ProcessHeapHandle<'_>) -> Result<Term, EtsError>,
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
    /// `db_free_table_continue` under the write lock.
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
}

/// `db_foreach_offheap(tb, func, arg)`: `func` with its `arg` is the closure.
type DbForeachOffheap = fn(&TableReadGuard<'_>, &mut dyn FnMut(&StoredTerm));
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
    db_take: hash::db_take_hash,
    db_put_dbterm: hash::db_put_dbterm_hash,
    db_delete_all_objects: hash::db_delete_all_objects_hash,
    db_delete_all_objects_get_nitems_from_holder:
        hash::db_delete_all_objects_get_nitems_from_holder_hash,
    db_free_table_continue: hash::db_free_table_continue_hash,
    db_foreach_offheap: hash::db_foreach_offheap_hash,
    db_get_binary_info: hash::db_get_binary_info_hash,
    db_raw_first: hash::db_raw_first_hash,
    db_raw_next: hash::db_raw_next_hash,
    db_first_lookup: hash::db_first_lookup_hash,
    db_next_lookup: hash::db_next_lookup_hash,
    db_last_lookup: hash::db_first_lookup_hash,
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
    db_take: tree::db_take_tree,
    db_put_dbterm: tree::db_put_dbterm_tree,
    db_delete_all_objects: tree::db_delete_all_objects_tree,
    db_delete_all_objects_get_nitems_from_holder:
        tree::db_delete_all_objects_get_nitems_from_holder_tree,
    db_free_table_continue: tree::db_free_table_continue_tree,
    db_foreach_offheap: tree::db_foreach_offheap_tree,
    db_get_binary_info: tree::db_get_binary_info_tree,
    db_raw_first: tree::db_first_tree,
    db_raw_next: tree::db_next_tree,
    db_first_lookup: tree::db_first_lookup_tree,
    db_next_lookup: tree::db_next_lookup_tree,
    db_last_lookup: tree::db_last_lookup_tree,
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
    db_take: catree::db_take_catree,
    db_put_dbterm: catree::db_put_dbterm_catree,
    db_delete_all_objects: catree::db_delete_all_objects_catree,
    db_delete_all_objects_get_nitems_from_holder:
        catree::db_delete_all_objects_get_nitems_from_holder_catree,
    db_free_table_continue: catree::db_free_table_continue_catree,
    db_foreach_offheap: catree::db_foreach_offheap_catree,
    db_get_binary_info: catree::db_get_binary_info_catree,
    db_raw_first: catree::db_first_catree,
    db_raw_next: catree::db_next_catree,
    db_first_lookup: catree::db_first_lookup_catree,
    db_next_lookup: catree::db_next_lookup_catree,
    db_last_lookup: catree::db_last_lookup_catree,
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
    fix_count: AtomicUsize,
    /// `DbTable.common.all`, changed only by the creating scheduler.
    all: raw::TableListLinks,
    /// `DbTable.common.owned`, changed under the owning process STATUS lock.
    owned: raw::TableListLinks,
    /// `DbTable.common.rwlock`. Single-scheduler nodes leave it uninitialized.
    rwlock: std::mem::MaybeUninit<arinsal_alloc::ethread::ErtsRwMtx>,
    /// `DbTable.common.fixlock`. Single-scheduler nodes leave it uninitialized.
    fixlock: std::mem::MaybeUninit<arinsal_alloc::ethread::ErtsMtx>,
    is_thread_safe: Cell<bool>,
    /// `DbTable.common.type`: the immutable copy of the status at creation.
    r#type: u32,
    owner: Cell<Term>,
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
    status: Cell<u32>,
    keypos: i32,
    compress: bool,
    continuation_ctx: raw::InsertListContinuation,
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
}

impl DbTable {
    /// `tb->common`.
    #[inline(always)]
    pub(in crate::db) fn common(&self) -> &DbTableCommon {
        &self.common
    }

    /// The `DbTable *` a deletion continues on; the deletion's refc keeps it.
    // Port of erts/emulator/beam/erl_db.c (ets_delete_1), OTP-29.1.1.
    pub fn deleting_table(&self) -> OwnedTable {
        OwnedTable::from_ref(self)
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
    pub fn tid_clear(&self) -> Option<(usize, OwnedTable)> {
        let reference = self
            .common()
            .btid
            .downcast_ref::<TableReference>()
            .expect("ETS tid indirection");
        reference.table.clear(self).then(|| {
            raw::table_dec_refc(self, 1);
            (
                arinsal_erts_process::unique::ref_numbers_thr_id(self.common().btid.id()),
                OwnedTable::from_ref(self),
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
        Ok(Some(named))
    }

    /// The common part of a new table and the options its `db_create` reads.
    // Port of erts/emulator/beam/erl_db.c (ets_new_2), OTP-29.1.1.
    fn ets_new_common(
        creation: TableOptions,
        btid: MagicBin,
    ) -> Result<(DbTableCommon, DbCreate), EtsError> {
        let status = creation.status_bits();
        // Port of erts/emulator/beam/erl_db.c (ets_new_2: erts_flxctr_init with
        // `status & DB_FINE_LOCKED && is_decentralized_counters`), OTP-29.1.1.
        let counters = flxctr::FlxCtr::new(
            creation.decentralized_counters
                && creation.write_concurrency != WriteConcurrency::Disabled,
        );
        let heir_data = dbterm::HeirData::new(
            &counters,
            creation
                .heir
                .filter(|heir| heir.transfer)
                .map_or(Term::NON_VALUE, |heir| heir.data),
        )?;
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
            owner: Cell::new(creation.owner),
            heir: Cell::new(creation.heir.map_or(Term::NON_VALUE, |heir| heir.pid)),
            heir_data: Cell::new(heir_data),
            heir_started_interval: Cell::new(creation.heir.map_or(0, |heir| heir.started_interval)),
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
            status: Cell::new(status),
            keypos: creation.keypos as i32,
            compress: creation.compressed,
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
        Ok((
            common,
            DbCreate {
                write_concurrency: creation.write_concurrency,
                read_concurrency: creation.read_concurrency,
            },
        ))
    }

    /// Service a pending auto hash lock-array adjustment before acquiring a BIF's table lock.
    // Port of erts/emulator/beam/erl_db_hash.h (DB_HASH_ADAPT_NUMBER_OF_LOCKS) and
    // erl_db_hash.c (db_hash_adapt_number_of_locks), OTP-29.1.1.
    #[inline]
    pub fn adapt_hash_locks(&self) {
        if self.common().r#type & (DB_ORDERED_SET | DB_CA_ORDERED_SET | DB_FINE_LOCKED_AUTO)
            == DB_FINE_LOCKED_AUTO
            && self.hash_suffix().is_some_and(|hash| {
                hash.lock_array_resize_state.load(AtomicOrdering::Relaxed)
                    != raw::hash_table::RESIZE_NORMAL
            })
        {
            self.adapt_number_of_locks();
        }
    }

    #[cold]
    fn adapt_number_of_locks(&self) {
        let mut table = self.write();
        let fixed = table.is_fixed();
        let hash = table.hash_mut();
        let resize_state = &self
            .hash_suffix()
            .expect("hash table")
            .lock_array_resize_state;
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

impl Drop for DbTableCommon {
    fn drop(&mut self) {
        self.destroy_rwlock();
        self.destroy_fixlock();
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

    // Port of erts/emulator/beam/erl_db.c (free_fixations_op), OTP-29.1.1.
    fn get_for_exit_fixation<'a>(&self, tid: &'a Tid) -> Result<TableWriteGuard<'a>, EtsError> {
        let table = tid.0.table_ref().ok_or(EtsError::NoTable)?;
        let table = table.write();
        if table.is_detached() {
            return Err(EtsError::NoTable);
        }
        Ok(table)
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

    /// `save_owned_table(p, tb)`: link `tb` last into the circular list of the process whose
    /// `ERTS_PSD_ETS_OWNED_TABLES` slot is `first`. The caller holds that process's
    /// ERTS_PROC_LOCK_STATUS.
    // Port of erts/emulator/beam/erl_db.c:628-650 (save_owned_table), OTP-29.1.1.
    pub fn save_owned_table(
        first: &mut Option<OwnedTable>,
        table: &DbTable,
    ) -> Result<(), EtsError> {
        if let Some(head) = first.as_ref() {
            let head_table = head.table();
            let tail_table = head_table.common().owned.prev().ok_or(EtsError::NoTable)?;
            raw::table_inc_refc(table);
            tail_table.common().owned.set_next(Some(table));
            head_table.common().owned.set_prev(Some(table));
            table.common().owned.set_prev(Some(tail_table));
            table.common().owned.set_next(Some(head_table));
        } else {
            raw::table_inc_refc(table);
            table.common().owned.set_prev(Some(table));
            table.common().owned.set_next(Some(table));
            *first = Some(OwnedTable::from_ref(table));
        }
        Ok(())
    }

    /// `delete_owned_table(p, tb)`: unlink `tb` from the list of the process whose
    /// `ERTS_PSD_ETS_OWNED_TABLES` slot is `first`, moving the head on when it was first. The
    /// caller holds that process's ERTS_PROC_LOCK_STATUS.
    // Port of erts/emulator/beam/erl_db.c:652-680 (delete_owned_table), OTP-29.1.1.
    pub fn delete_owned_table(
        first: &mut Option<OwnedTable>,
        table: &DbTable,
    ) -> Result<(), EtsError> {
        Self::delete_owned_table_for_table(first, table)
    }

    fn delete_owned_table_for_table(
        first: &mut Option<OwnedTable>,
        table: &DbTable,
    ) -> Result<(), EtsError> {
        let prev = table.common().owned.prev().ok_or(EtsError::NoTable)?;
        let next = table.common().owned.next().ok_or(EtsError::NoTable)?;
        if std::ptr::eq(next, table) {
            debug_assert!(std::ptr::eq(prev, table));
            debug_assert!(
                first
                    .as_ref()
                    .is_some_and(|head| std::ptr::eq(head.table(), table))
            );
            *first = None;
        } else {
            prev.common().owned.set_next(Some(next));
            next.common().owned.set_prev(Some(prev));
            if first
                .as_ref()
                .is_some_and(|head| std::ptr::eq(head.table(), table))
            {
                *first = Some(OwnedTable::from_ref(next));
            }
        }
        table.common().owned.clear();
        raw::table_dec_refc(table, 1);
        Ok(())
    }

    /// Release the first fixation in the exiting process's `ERTS_PSD_ETS_FIXED_TABLES` list.
    // Port of erts/emulator/beam/erl_db.c (`free_fixations_op`, `erts_db_process_exiting`).
    pub fn release_fixation(&self, process: &mut raw::ProcessFixations) -> Option<usize> {
        debug_assert_ne!(arinsal_erts_process::erts_get_scheduler_id(), 0);
        let fixation = process.take_first()?;
        let tid = Tid::from_magic(fixation.table.clone());
        let work = if let Ok(mut table) = self.get_for_exit_fixation(&tid) {
            table.release_exit_fixation(fixation.address)
        } else {
            raw::FixingProcs::free_detached(fixation.address);
            1
        };
        Some(work)
    }
}

fn count_external_identities(term: Term, counts: &mut HashMap<(Atom, u32), usize>) {
    let mut pending = vec![term];
    while let Some(term) = pending.pop() {
        match term.classify() {
            TermKind::Pid | TermKind::Port | TermKind::Ref => match term.identity() {
                Some(Identity::Pid { node, creation, .. })
                | Some(Identity::Port { node, creation, .. })
                | Some(Identity::Ref { node, creation, .. })
                    if node != arinsal_term::atoms::NONAME =>
                {
                    *counts.entry((node, creation)).or_default() += 1;
                }
                _ => {}
            },
            TermKind::Tuple | TermKind::Record | TermKind::List => {
                if let Some(elements) = term_sequence(term) {
                    pending.extend(elements);
                }
            }
            TermKind::Map => {
                if let Some(pairs) = arinsal_term::record_map_pairs(term) {
                    pending.extend(pairs.into_iter().flat_map(|(key, value)| [key, value]));
                }
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod stored_size_tests {
    use super::*;

    /// A compressed object without compressed elements is copied out with the size of its
    /// stored tuple. A zero size under-reserves the destination heap and the copy overruns it.
    #[test]
    fn compressed_object_copy_out_reserves_stored_size() {
        let _registration = crate::nif_test_support::register_ets_test_thread();
        let mut source = VecHeap::new();
        let object = TermBuilder::new(&mut source)
            .tuple(&[
                Term::small(0).unwrap(),
                Term::small(7).unwrap(),
                Term::small(1).unwrap(),
            ])
            .unwrap();
        let stored = StoredTerm::copy_for_table::<()>(None, object, true, 2).unwrap();
        let mut out = VecHeap::new();
        let copy = stored.copy_out(2, 0, &mut out).unwrap();
        assert_eq!(out.used_words(), arinsal_term::size_object(copy));
    }

    /// A source term may point into the DbTerm being overwritten. Keep that block readable until
    /// the replacement has been fully copied, as `db_finalize_resize` does.
    #[test]
    fn overwrite_from_input_reads_its_own_block() {
        let _registration = crate::nif_test_support::register_ets_test_thread();
        let mut source = VecHeap::new();
        let list = {
            let mut builder = TermBuilder::new(&mut source);
            let items: Vec<Term> = (0..40).map(|i| Term::small(i).unwrap()).collect();
            builder.list_from_slice(&items)
        };
        let object = TermBuilder::new(&mut source)
            .tuple(&[Term::small(1).unwrap(), list])
            .unwrap();
        let mut stored = StoredTerm::copy_for_table::<()>(None, object, false, 1).unwrap();
        let expected = arinsal_term::size_object(object);
        let own = stored.term();
        let replacement = StoredTerm::copy_for_table(None, own, false, 1).unwrap();
        stored.replace_row(replacement);
        let mut out = VecHeap::new();
        let copy = stored.copy_out(1, 0, &mut out).unwrap();
        assert_eq!(arinsal_term::size_object(copy), expected);
        assert!(arinsal_term::exact_eq(copy, object));
    }

    /// `copy_shallow` of a stored block equals the structural copy for every term kind,
    /// including those whose owners it links into the destination (reference-counted binaries).
    #[test]
    fn shallow_copy_out_matches_structural_copy() {
        let _registration = crate::nif_test_support::register_ets_test_thread();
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
            pid: Term::pid(4, 0).unwrap(),
            dispatch: Default::default(),
            dispatch_epoch: Default::default(),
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
                let object = TermBuilder::new(&mut source)
                    .tuple(&[key, element])
                    .unwrap();
                cases.push(($name, object, $shallow));
            }};
        }
        object!("immediates", true, |b| b
            .tuple(&[Term::small(7).unwrap(), Term::NIL])
            .unwrap());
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
            let inner = b.tuple(&[Term::small(5).unwrap()]).unwrap();
            b.flatmap_from_pairs(&[(Term::small(1).unwrap(), inner)])
                .unwrap()
        });
        object!("nested", true, |b| {
            let inner = b.tuple(&[Term::small(5).unwrap(), Term::NIL]).unwrap();
            let list = b.list_from_slice(&[inner, Term::small(9).unwrap()]);
            b.tuple(&[list, inner]).unwrap()
        });
        object!("empty tuple", true, |b| b.tuple(&[]).unwrap());
        object!("local fun", true, |b| b
            .local_fun(&fun_entry, &[Term::small(42).unwrap()])
            .unwrap());
        object!("export fun", true, |b| {
            b.export_fun(Arc::new(ExportEntry::new(module, function, 1)))
        });
        for (name, object, shallow) in cases {
            let stored = StoredTerm::copy_for_table::<()>(None, object, false, 1).unwrap();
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
    }

    #[test]
    fn dbterm_layout_matches_erts_word_sizes() {
        use std::mem::size_of;
        use std::sync::mpsc::channel;
        let _registration = crate::nif_test_support::register_ets_test_thread();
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
        let (send, receive) = channel::<[u64; 4]>();
        arinsal_drv::misc_aux_work::schedule_owned(1, move || {
            let mut heap = VecHeap::new();
            let pair = TermBuilder::new(&mut heap)
                .tuple(&[Term::small(1).unwrap(), Term::small(2).unwrap()])
                .unwrap();
            let before = arinsal_alloc::typed::ets_allocation_bytes();
            let hash_row = StoredTerm::copy_for_table::<HashPrefix>(None, pair, false, 1).unwrap();
            let after_hash = arinsal_alloc::typed::ets_allocation_bytes();
            let tree_row = StoredTerm::copy_for_table::<TreePrefix>(None, pair, false, 1).unwrap();
            let after_tree = arinsal_alloc::typed::ets_allocation_bytes();
            drop((hash_row, tree_row));
            let after_drop = arinsal_alloc::typed::ets_allocation_bytes();
            send.send([before, after_hash, after_tree, after_drop])
                .unwrap();
        });
        let [before, after_hash, after_tree, after_drop] = receive.recv().unwrap();
        similar_asserts::assert_eq!(after_hash - before, 64);
        similar_asserts::assert_eq!(after_tree - after_hash, 72);
        similar_asserts::assert_eq!(after_drop, before);
    }
}
