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
pub use raw::{TableReadGuard, TableWriteGuard};
pub mod rwmtx;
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
use tree::{InsertResult, Node, TreeRoot};
pub use tree_select::{
    SavedKey, ScanPosition, TREE_SELECT_ITERATIONS, TreeModifyEnd, TreeScanEnd, past_end_condition,
};

use arinsal_arith::{ArithError, big};
use arinsal_erts_process::{ErtsSchedulerData, erl_time_sup};
use arinsal_term::{
    Atom, HeapAlloc, HeapReservation, Identity, MagicBin, Term, TermBuilder, TermError, TermKind,
    VecHeap, atoms, cmp, cons_at, copy_term, exact_eq, global_atoms, neg_bignum_prefix_at,
    pos_bignum_prefix_at, term_sequence, tuple2_at, tuple3_at,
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

/// A `DbTable *` that does not count a reference of its own: the owner-list head
/// (`ERTS_PSD_ETS_OWNED_TABLES`), a deletion in progress, or a scheduled list removal. The
/// table's `common.refc` held by that list or deletion keeps it allocated.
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
    /// The operation is deliberately unavailable.
    Unsupported(&'static str),
    /// Term copy or allocation failed.
    Term(TermError),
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
        Self::Term(value)
    }
}

fn integer_is_negative(term: Term) -> bool {
    term.as_small()
        .map_or_else(|| term.is_negative_bignum(), |value| value < 0)
}

fn arithmetic_error(error: ArithError) -> EtsError {
    match error {
        ArithError::SystemLimit => EtsError::Term(TermError::SystemLimit),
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
            return Ok(copy_term(element, dst)?);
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

#[cfg(any())]
mod _obsolete_ordered_treap {
    use super::*;
    struct Node {
        object: DbTerm,
        priority: u64,
        size: usize,
        left: Option<Box<Node>>,
        right: Option<Box<Node>>,
    }

    impl Node {
        fn new(object: DbTerm, keypos: usize) -> Box<Self> {
            let priority = internal_hash(object.key(keypos));
            Box::new(Self {
                object,
                priority,
                size: 1,
                left: None,
                right: None,
            })
        }

        fn count(node: &Option<Box<Self>>) -> usize {
            node.as_ref().map_or(0, |node| node.size)
        }

        fn refresh(&mut self) {
            self.size = 1 + Self::count(&self.left) + Self::count(&self.right);
        }

        fn rotate_right(mut root: Box<Self>) -> Box<Self> {
            let mut new_root = root.left.take().unwrap();
            root.left = new_root.right.take();
            root.refresh();
            new_root.right = Some(root);
            new_root.refresh();
            new_root
        }

        fn rotate_left(mut root: Box<Self>) -> Box<Self> {
            let mut new_root = root.right.take().unwrap();
            root.right = new_root.left.take();
            root.refresh();
            new_root.left = Some(root);
            new_root.refresh();
            new_root
        }

        fn insert(root: Option<Box<Self>>, object: DbTerm, keypos: usize) -> Box<Self> {
            let Some(mut root) = root else {
                return Self::new(object, keypos);
            };
            match cmp(object.key(keypos), root.object.key(keypos)) {
                Ordering::Equal => root.object = object,
                Ordering::Less => {
                    root.left = Some(Self::insert(root.left.take(), object, keypos));
                    if root.left.as_ref().unwrap().priority < root.priority {
                        root = Self::rotate_right(root);
                    }
                }
                Ordering::Greater => {
                    root.right = Some(Self::insert(root.right.take(), object, keypos));
                    if root.right.as_ref().unwrap().priority < root.priority {
                        root = Self::rotate_left(root);
                    }
                }
            }
            root.refresh();
            root
        }

        fn merge(left: Option<Box<Self>>, right: Option<Box<Self>>) -> Option<Box<Self>> {
            match (left, right) {
                (None, other) | (other, None) => other,
                (Some(mut left), Some(mut right)) => {
                    if left.priority <= right.priority {
                        left.right = Self::merge(left.right.take(), Some(right));
                        left.refresh();
                        Some(left)
                    } else {
                        right.left = Self::merge(Some(left), right.left.take());
                        right.refresh();
                        Some(right)
                    }
                }
            }
        }

        fn remove(root: Option<Box<Self>>, key: Term, keypos: usize) -> Option<Box<Self>> {
            let mut root = root?;
            match cmp(key, root.object.key(keypos)) {
                Ordering::Equal => Self::merge(root.left.take(), root.right.take()),
                Ordering::Less => {
                    root.left = Self::remove(root.left.take(), key, keypos);
                    root.refresh();
                    Some(root)
                }
                Ordering::Greater => {
                    root.right = Self::remove(root.right.take(), key, keypos);
                    root.refresh();
                    Some(root)
                }
            }
        }

        fn get(root: &Option<Box<Self>>, key: Term, keypos: usize) -> Option<&StoredTerm> {
            let mut node = root.as_deref();
            while let Some(current) = node {
                match cmp(key, current.object.key(keypos)) {
                    Ordering::Equal => return Some(&current.object),
                    Ordering::Less => node = current.left.as_deref(),
                    Ordering::Greater => node = current.right.as_deref(),
                }
            }
            None
        }

        fn nth(root: &Option<Box<Self>>, index: usize) -> Option<&StoredTerm> {
            let mut node = root.as_deref()?;
            let mut index = index;
            loop {
                let left = Self::count(&node.left);
                match index.cmp(&left) {
                    Ordering::Less => node = node.left.as_deref()?,
                    Ordering::Equal => return Some(&node.object),
                    Ordering::Greater => {
                        index -= left + 1;
                        node = node.right.as_deref()?;
                    }
                }
            }
        }

        fn walk<'a>(root: &'a Option<Box<Self>>, out: &mut Vec<&'a DbTerm>) {
            if let Some(node) = root {
                Self::walk(&node.left, out);
                out.push(&node.object);
                Self::walk(&node.right, out);
            }
        }

        fn scan_after<F>(
            root: &Option<Box<Self>>,
            cursor: Option<Term>,
            reverse: bool,
            keypos: usize,
            visit: &mut F,
        ) -> Result<bool, EtsError>
        where
            F: FnMut(&StoredTerm) -> Result<bool, EtsError>,
        {
            let Some(node) = root else {
                return Ok(false);
            };
            if let Some(cursor) = cursor {
                let order = cmp(node.object.key(keypos), cursor);
                if !reverse && order != Ordering::Greater {
                    return Self::scan_after(&node.right, Some(cursor), reverse, keypos, visit);
                }
                if reverse && order != Ordering::Less {
                    return Self::scan_after(&node.left, Some(cursor), reverse, keypos, visit);
                }
            }
            let (first, second) = if reverse {
                (&node.right, &node.left)
            } else {
                (&node.left, &node.right)
            };
            if Self::scan_after(first, cursor, reverse, keypos, visit)? {
                return Ok(true);
            }
            if visit(&node.object)? {
                return Ok(true);
            }
            Self::scan_after(second, cursor, reverse, keypos, visit)
        }
    }
}

#[cfg(any())]
mod _obsolete_hashmap_store {
    use super::*;
    struct HashStorage {
        // The hash is for distribution only. Exact key equality resolves collisions.
        buckets: HashMap<u64, Vec<DbTerm>, BuildHasherDefault<PrehashedU64>>,
        next_order: u64,
        size: usize,
        size_bias: isize,
        nactive: usize,
        deleted: Vec<DbTerm>,
    }

    impl HashStorage {
        fn slot_index(&self, hash: u64) -> usize {
            // Port of erl_db_hash.c (hash_to_ix), OTP-29.1.1.
            let mask = self.nactive.next_power_of_two() - 1;
            let index = ((hash >> 1) as usize) & mask;
            if index >= self.nactive {
                index & (mask >> 1)
            } else {
                index
            }
        }

        fn ordered(&self, keypos: usize) -> Vec<&StoredTerm> {
            let mut objects: Vec<_> = self
                .buckets
                .values()
                .flat_map(|bucket| bucket.iter())
                .collect();
            self.sort_ordered(&mut objects, keypos);
            objects
        }

        fn ordered_with_deleted(&self, keypos: usize) -> Vec<&StoredTerm> {
            let mut objects: Vec<_> = self
                .buckets
                .values()
                .flat_map(|bucket| bucket.iter())
                .chain(&self.deleted)
                .collect();
            self.sort_ordered(&mut objects, keypos);
            objects
        }

        fn sort_ordered(&self, objects: &mut Vec<&StoredTerm>, keypos: usize) {
            objects.sort_unstable_by_key(|object| {
                (
                    self.slot_index(internal_hash(object.key(keypos))),
                    object.group_order,
                    u64::MAX - object.order,
                )
            });
        }

        fn objects(&self, key: Term) -> &[DbTerm] {
            self.objects_hash(internal_hash(key))
        }

        fn objects_hash(&self, hash: u64) -> &[DbTerm] {
            self.buckets.get(&hash).map(Vec::as_slice).unwrap_or(&[])
        }

        fn shrink_after_delete(&mut self, keypos: usize) {
            // Port of erts/emulator/beam/erl_db_hash.c,3743 (calc_shrink_limit,
            // shrink), OTP-29.1.1. OTP joins at most five buckets per delete.
            for _ in 0..5 {
                let nslots = if self.nactive <= 256 {
                    256
                } else {
                    256 + (self.nactive - 256).div_ceil(2048) * 2048
                };
                if nslots < 4352 || self.size >= (nslots - 2048) / 2 || self.nactive <= 256 {
                    break;
                }
                let source = self.nactive - 1;
                let destination = source & ((self.nactive.next_power_of_two() - 1) >> 1);
                let ordered = self.ordered(keypos);
                let mut ranks = HashMap::new();
                let mut rank = 0_u64;
                for slot in [source, destination] {
                    let mut last_group = None;
                    for object in ordered
                        .iter()
                        .copied()
                        .filter(|object| self.slot_index(internal_hash(object.key(keypos))) == slot)
                    {
                        if last_group != Some(object.group_order) {
                            rank += 1;
                            last_group = Some(object.group_order);
                        }
                        ranks.insert(object.order, rank);
                    }
                }
                for bucket in self.buckets.values_mut() {
                    for object in bucket {
                        if let Some(&new_rank) = ranks.get(&object.order) {
                            object.group_order = new_rank;
                        }
                    }
                }
                self.nactive -= 1;
            }
        }
    }
}

/// The live member of the table's `union db_table` suffix, selected by `common.type`.
// Port of erts/emulator/beam/erl_db.h (union db_table), OTP-29.1.1.
#[derive(Clone, Copy)]
pub(in crate::db) enum Storage<'a> {
    Hash(&'a HashStorage),
    Ordered(&'a TreeRoot),
    CATree(&'a CATree),
}

/// `Storage` under the exclusive table lock.
pub(in crate::db) enum StorageMut<'a> {
    Hash(&'a mut HashStorage),
    Ordered(&'a mut TreeRoot),
    CATree(&'a mut CATree),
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
    pub(crate) local: Cell<Option<crate::natives::ets::ListInsertState>>,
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

    /// Check `DB_WRITE` or `DB_READ` before inspecting the caller or transition state.
    // Port of erts/emulator/beam/erl_db.c (db_get_table_aux), OTP-29.1.1.
    #[inline]
    pub fn permits_access(&self, write: bool) -> bool {
        let what = if write {
            DB_PUBLIC
        } else {
            DB_PROTECTED | DB_PUBLIC
        };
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
                let Storage::Hash(storage) = self.storage() else {
                    unreachable!("explicit lock count is hash-only");
                };
                WriteConcurrency::Fixed(storage.lock_count())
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
        match self.storage() {
            Storage::Ordered(_) => TreeRoot::count(&self.common().counters),
            Storage::CATree(tree) => tree.count(&self.common().counters),
            // An unsigned view of the signed counter: erts reads it as Uint, so a counter pushed
            // below zero by pseudo-deleted siblings (db_take_hash) wraps.
            Storage::Hash(_) => self.common().counters.read_approx(NITEMS_COUNTER_ID) as usize,
        }
    }

    /// Whether the table has no objects.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Set the CA-tree test split mode for one ETS table.
    pub fn debug_force_split(&self, on: bool) -> bool {
        if let Storage::CATree(tree) = self.storage() {
            tree.force_split(&self.common().counters, on);
            true
        } else {
            false
        }
    }

    /// Set the CA-tree randomized split/join test mode for one ETS table.
    pub fn debug_random_split_join(&self, on: bool) -> bool {
        if let Storage::CATree(tree) = self.storage() {
            tree.debug_random_split_join(on);
            true
        } else {
            false
        }
    }

    /// Return core table metadata. The VM adds memory and scheduler details.
    pub fn info(&self) -> TableInfo {
        let key_count = match self.storage() {
            Storage::Ordered(_) => TreeRoot::count(&self.common().counters),
            Storage::CATree(tree) => tree.count(&self.common().counters),
            Storage::Hash(storage) => storage.key_count(self.keypos()),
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
                Some(heir) => Ok(copy_term(heir.pid, dst)?),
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
            atoms::NODE => Ok(copy_term(node, dst)?),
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
            atoms::DATA => Err(EtsError::Unsupported("ets:info data print side effect")),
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
        Ok(TermBuilder::new(dst).list_from_iter(items)?)
    }

    fn stats_term<H: HeapAlloc>(&self, dst: &mut H) -> Result<Term, EtsError> {
        match self.storage() {
            Storage::Ordered(_) => Ok(Term::atom(arinsal_term::atoms::FALSE)),
            Storage::CATree(tree) => {
                let (bases, depth) = tree.stats();
                let routes = Term::small((bases - 1) as i64).ok_or(EtsError::BadArg)?;
                let bases = Term::small(bases as i64).ok_or(EtsError::BadArg)?;
                let depth = Term::small(depth as i64).ok_or(EtsError::BadArg)?;
                Ok(TermBuilder::new(dst).tuple(&[routes, bases, depth])?)
            }
            Storage::Hash(storage) => {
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

    /// Insert one live source term into a hash or CA-tree table under its bucket or base-node
    /// lock, so that an overwrite reuses the existing DbTerm block.
    // Port of erts/emulator/beam/erl_db_hash.c (db_put_hash) and erl_db_catree.c
    // (db_put_catree), OTP-29.1.1.
    pub fn insert_term_shared(&self, object: Term, new_only: bool) -> Result<bool, EtsError> {
        let key = key_of(object, self.keypos())?;
        match self.storage() {
            Storage::Hash(storage) => storage.insert_term_shared(
                &self.common().counters,
                object,
                key,
                ets_hash(key),
                self.source_insert_options(new_only),
                &self.common().fix_count,
                self.hash_resize_state(),
            ),
            Storage::CATree(tree) => tree.insert_term(
                &self.common().counters,
                object,
                key,
                self.db_table().is_compressed(),
                new_only,
            ),
            Storage::Ordered(_) => Err(EtsError::BadArg),
        }
    }
}

impl TableWriteGuard<'_> {
    /// Insert one source term under the table's exclusive lock, reusing an overwritten block as
    /// erts' `db_put_*` do.
    // Port of erts/emulator/beam/erl_db_hash.c (db_put_hash) and erl_db_tree.c
    // (db_put_tree_common), OTP-29.1.1.
    pub fn insert_term(&mut self, object: Term, new_only: bool) -> Result<bool, EtsError> {
        let counters = &self.common().counters;
        let key = key_of(object, self.keypos())?;
        let options = self.source_insert_options(new_only);
        let keypos = self.keypos();
        let compressed = self.db_table().is_compressed();
        let fixed = &self.common().fix_count;
        match self.storage_mut() {
            StorageMut::Hash(storage) => {
                storage.insert_term_exclusive(counters, object, key, ets_hash(key), options, fixed)
            }
            StorageMut::Ordered(root) => {
                let result = root.put_term(counters, object, key, keypos, compressed, new_only)?;
                Ok(!matches!(result, InsertResult::Exists))
            }
            StorageMut::CATree(tree) => {
                tree.insert_term(counters, object, key, compressed, new_only)
            }
        }
    }
}

impl TableReadGuard<'_> {
    /// Look up the key in an object without copying the object into table storage.
    pub fn member_object(&self, object: Term) -> Result<bool, EtsError> {
        self.member_object_at(object, arinsal_term::current_reader_group())
    }

    /// Look up the key in an object in reader group `group`.
    pub fn member_object_at(&self, object: Term, group: usize) -> Result<bool, EtsError> {
        let key = key_of(object, self.keypos())?;
        Ok(self.member_at(key, group))
    }
}

impl TableReadGuard<'_> {
    /// Store a prepared object through a shared reference when the storage synchronizes its own
    /// writers (a CA tree), returning `None`; any other storage hands the object back for
    /// `insert_prepared` under the exclusive table lock.
    // Port of erts/emulator/beam/erl_db_catree.c (db_put_catree: only the route and
    // base-node locks are taken, not the table lock), OTP-29.1.1.
    pub fn insert_shared(&self, prepared: PreparedObject) -> Option<PreparedObject> {
        match self.storage() {
            Storage::CATree(tree) => {
                tree.insert(&self.common().counters, prepared.stored.tree_object());
                None
            }
            Storage::Hash(storage) if self.db_table().is_fine_locked() => {
                storage.insert_shared(
                    &self.common().counters,
                    prepared.stored.hash_object(),
                    prepared.hash,
                    self.table_type(),
                    self.keypos(),
                    (&self.common().fix_count, self.hash_resize_state()),
                    false,
                );
                None
            }
            _ => Some(prepared),
        }
    }

    /// Delete all objects at a key through the table's hash stripe or CA-tree base lock.
    // Port of erts/emulator/beam/erl_db_hash.c (db_erase_hash) and
    // erl_db_catree.c (db_erase_catree), OTP-29.1.1.
    pub fn delete_key_shared(&self, key: Term) {
        match self.storage() {
            Storage::Hash(storage) => {
                storage.delete_key_shared(
                    &self.common().counters,
                    key,
                    ets_hash(key),
                    self.keypos(),
                    &self.common().fix_count,
                    self.hash_resize_state(),
                );
            }
            Storage::CATree(tree) => {
                tree.delete(&self.common().counters, key);
            }
            Storage::Ordered(_) => unreachable!("ordered trees take an exclusive table lock"),
        }
    }

    /// Delete matching copies of one object through the table's hash stripe.
    pub fn delete_object_shared(&self, object: Term) -> Result<(), EtsError> {
        let key = key_of(object, self.keypos())?;
        match self.storage() {
            Storage::Hash(storage) => storage.delete_object_shared(
                &self.common().counters,
                key,
                ets_hash(key),
                self.keypos(),
                object,
                self.table_type(),
                (&self.common().fix_count, self.hash_resize_state()),
            ),
            Storage::CATree(tree) => tree.delete_object(&self.common().counters, key, object),
            Storage::Ordered(_) => unreachable!("ordered trees take an exclusive table lock"),
        }
        Ok(())
    }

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
            let Storage::CATree(tree) = self.storage() else {
                unreachable!("ordered trees take an exclusive table lock");
            };
            return update_counter_catree(
                tree,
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
        let Storage::Hash(storage) = self.storage() else {
            unreachable!("a set uses hash storage");
        };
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
    /// Store an object built by [`DbTable::prepare_object`] like `insert` of a single object.
    pub fn insert_prepared(&mut self, prepared: PreparedObject) {
        self.put_hashed(prepared.stored, prepared.hash, false);
    }

    /// Store one object and return extra reductions spent comparing same-key bag objects.
    // Port of erts/emulator/beam/erl_db_hash.c (db_put_dbterm_hash), OTP-29.1.1.
    pub fn insert_prepared_counted(&mut self, prepared: PreparedObject) -> usize {
        self.put_hashed_counted(prepared.stored, prepared.hash, false)
    }
}

impl TableReadGuard<'_> {
    /// Look up one already prepared key without copying the object.
    // Port of erts/emulator/beam/erl_db.c (ets_insert_new_2_dbterm_list_has_member), OTP-29.1.1.
    pub fn member_prepared(&self, prepared: &PreparedObject) -> bool {
        self.member_prepared_at(prepared, arinsal_term::current_reader_group())
    }

    /// Look up one prepared key in reader group `group`.
    pub fn member_prepared_at(&self, prepared: &PreparedObject, group: usize) -> bool {
        self.member_hashed(prepared.stored.key(self.keypos()), prepared.hash, group)
    }
}

impl TableWriteGuard<'_> {
    /// Insert a prepared object if its key has no live entry, under its hash stripe.
    // Port of erts/emulator/beam/erl_db.c (ets_insert_new_2) and
    // erl_db_hash.c (db_put_hash with key_clash_fail), OTP-29.1.1.
    pub fn insert_new_prepared(&mut self, prepared: PreparedObject) -> bool {
        let counters = &self.common().counters;
        let fixed = self.is_fixed();
        let keypos = self.keypos();
        let table_type = self.table_type();
        match self.storage_mut() {
            StorageMut::Hash(storage) => storage.insert_exclusive(
                counters,
                prepared.stored.hash_object(),
                prepared.hash,
                table_type,
                keypos,
                fixed,
                true,
            ),
            StorageMut::Ordered(root) => {
                let key = prepared.stored.key(keypos);
                let result = root.insert_with_key(
                    counters,
                    prepared.stored.tree_object(),
                    key,
                    keypos,
                    true,
                );
                matches!(result, InsertResult::Inserted)
            }
            StorageMut::CATree(tree) => tree.insert_new(counters, prepared.stored.tree_object()),
        }
    }
}

impl TableReadGuard<'_> {
    /// Insert a prepared object if its key has no live entry, under its hash stripe or CA-tree
    /// base-node lock.
    // Port of erts/emulator/beam/erl_db.c (ets_insert_new_2), OTP-29.1.1.
    pub fn insert_new_prepared_shared(&self, prepared: PreparedObject) -> Result<bool, EtsError> {
        match self.storage() {
            Storage::Hash(storage) => Ok(storage.insert_shared(
                &self.common().counters,
                prepared.stored.hash_object(),
                prepared.hash,
                self.table_type(),
                self.keypos(),
                (&self.common().fix_count, self.hash_resize_state()),
                true,
            )),
            Storage::CATree(tree) => {
                Ok(tree.insert_new(&self.common().counters, prepared.stored.tree_object()))
            }
            Storage::Ordered(_) => Err(EtsError::BadArg),
        }
    }
}

impl TableWriteGuard<'_> {
    /// Insert one or several objects. Validation and copying finish before mutation.
    pub fn insert(&mut self, objects: &[Term]) -> Result<(), EtsError> {
        if let [object] = objects {
            self.insert_term(*object, false)?;
            return Ok(());
        }
        for &object in objects {
            key_of(object, self.keypos())?;
        }
        for &object in objects {
            let hash = ets_hash(key_of(object, self.keypos())?);
            let stored = StoredObject::make(
                self.table_type(),
                self.db_table().is_compressed(),
                self.keypos(),
                object,
            )?;
            self.put_hashed(stored, hash, false);
        }
        Ok(())
    }

    fn put_hashed(&mut self, object: StoredObject, hash: u64, new_only: bool) {
        let _ = self.put_hashed_counted(object, hash, new_only);
    }

    fn put_hashed_counted(&mut self, object: StoredObject, hash: u64, new_only: bool) -> usize {
        let counters = &self.common().counters;
        let keypos = self.keypos();
        let fixed = self.is_fixed();
        let table_type = self.table_type();
        match self.storage_mut() {
            StorageMut::Ordered(root) => {
                root.insert(counters, object.tree_object(), keypos);
                0
            }
            StorageMut::CATree(tree) => {
                tree.insert(counters, object.tree_object());
                0
            }
            StorageMut::Hash(storage) => {
                let (accepted, extra_reds) = storage.insert_exclusive_counted(
                    counters,
                    object.hash_object(),
                    hash,
                    table_type,
                    keypos,
                    fixed,
                    new_only,
                );
                debug_assert!(accepted || new_only);
                extra_reds
            }
        }
    }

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
    pub fn continue_busy(&mut self, reds: &mut isize, group: usize) -> bool {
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
                if self.member_prepared_at(&ctx.pending[index], group) {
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

    /// Whether any of the prepared objects has a key already in the table.
    // Port of erts/emulator/beam/erl_db.c (ets_insert_new_2_dbterm_list_has_member),
    // OTP-29.1.1.
    pub fn any_member_prepared(&self, prepared: &[PreparedObject]) -> bool {
        self.any_member_prepared_at(prepared, arinsal_term::current_reader_group())
    }

    /// Whether any prepared key is present, in reader group `group`.
    pub fn any_member_prepared_at(&self, prepared: &[PreparedObject], group: usize) -> bool {
        prepared
            .iter()
            .any(|object| self.member_hashed(object.stored.key(self.keypos()), object.hash, group))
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

    /// Insert only if every key is absent. Returns `false` without mutation otherwise.
    pub fn insert_new(&mut self, objects: &[Term]) -> Result<bool, EtsError> {
        self.insert_new_at(objects, arinsal_term::current_reader_group())
    }

    /// Insert only if every key is absent, using reader group `group` for key checks.
    pub fn insert_new_at(&mut self, objects: &[Term], group: usize) -> Result<bool, EtsError> {
        self.insert_new_mode(objects, objects.len() == 1, group)
    }

    /// Insert the list form of `ets:insert_new/2`; OTP dispatches a one-element list as one object.
    pub fn insert_new_list(&mut self, objects: &[Term]) -> Result<bool, EtsError> {
        self.insert_new_list_at(objects, arinsal_term::current_reader_group())
    }

    /// Insert the list form of `ets:insert_new/2` in reader group `group`.
    pub fn insert_new_list_at(&mut self, objects: &[Term], group: usize) -> Result<bool, EtsError> {
        self.insert_new_mode(objects, objects.len() == 1, group)
    }

    fn insert_new_mode(
        &mut self,
        objects: &[Term],
        single: bool,
        group: usize,
    ) -> Result<bool, EtsError> {
        // Port of erts/emulator/beam/erl_db.c (ets_insert_new_2), OTP-29.1.1.
        if single {
            return self.insert_term(objects[0], true);
        }
        for &object in objects {
            key_of(object, self.keypos())?;
        }
        for &object in objects {
            if self.member_at(key_of(object, self.keypos())?, group) {
                return Ok(false);
            }
        }
        let mut prepared = Vec::with_capacity(objects.len());
        for &object in objects {
            prepared.push(StoredObject::make(
                self.table_type(),
                self.db_table().is_compressed(),
                self.keypos(),
                object,
            )?);
        }
        for object in prepared {
            let hash = ets_hash(object.key(self.keypos()));
            self.put_hashed(object, hash, single);
        }
        Ok(true)
    }
}

impl TableReadGuard<'_> {
    /// Visit every live object stored under `key` before releasing its bucket lock.
    fn try_for_matching(
        &self,
        key: Term,
        mut visit: impl FnMut(&StoredTerm) -> Result<(), EtsError>,
    ) -> Result<usize, EtsError> {
        let mut count = 0;
        match self.storage() {
            Storage::Ordered(root) => {
                if let Some(object) = root.get(&self.common().counters, key, self.keypos()) {
                    visit(object)?;
                    count = 1;
                }
            }
            Storage::CATree(tree) => {
                count = tree.with_matching(&self.common().counters, key, |object| {
                    if let Some(object) = object {
                        visit(object)?;
                        return Ok::<_, EtsError>(1);
                    }
                    Ok(0)
                })?;
            }
            Storage::Hash(storage) => {
                let hash = ets_hash(key);
                storage.with_objects_hash(hash, |objects| {
                    for node in objects {
                        if node.prefix.hvalue() == hash && exact_eq(node.key(self.keypos()), key) {
                            visit(node)?;
                            count += 1;
                        }
                    }
                    Ok::<_, EtsError>(())
                })?;
            }
        }
        Ok(count)
    }

    /// Copy all objects at a key into the caller's heap.
    pub fn lookup<H: HeapAlloc>(&self, key: Term, dst: &mut H) -> Result<Vec<Term>, EtsError> {
        self.lookup_at(key, arinsal_term::current_reader_group(), dst)
    }

    /// Copy all objects at a key in reader group `group`.
    pub fn lookup_at<H: HeapAlloc>(
        &self,
        key: Term,
        group: usize,
        dst: &mut H,
    ) -> Result<Vec<Term>, EtsError> {
        let mut objects = Vec::new();
        self.lookup_into_at(key, group, dst, &mut objects)?;
        Ok(objects)
    }

    /// Copy objects at a key into caller-owned result storage.
    pub fn lookup_into<H: HeapAlloc>(
        &self,
        key: Term,
        dst: &mut H,
        objects: &mut Vec<Term>,
    ) -> Result<(), EtsError> {
        self.lookup_into_at(key, arinsal_term::current_reader_group(), dst, objects)
    }

    /// Copy objects at a key into caller-owned result storage in reader group `group`.
    pub fn lookup_into_at<H: HeapAlloc>(
        &self,
        key: Term,
        group: usize,
        dst: &mut H,
        objects: &mut Vec<Term>,
    ) -> Result<(), EtsError> {
        objects.clear();
        self.lookup_hashed_into(key, ets_hash(key), group, dst, objects)
    }

    /// Copy all objects at a key into the caller's heap as an ETS result list, consing each
    /// copied object straight onto the list so no intermediate vector is built.
    // Port of erts/emulator/beam/erl_db_hash.c (db_get_hash) and erl_db_tree.c (db_get_tree),
    // OTP-29.1.1: the bucket chain is walked in order and every match is consed in front of
    // the result, which is the reversed chain order `lookup` returns.
    pub fn lookup_list<H: HeapAlloc>(&self, key: Term, dst: &mut H) -> Result<Term, EtsError> {
        self.lookup_list_at(key, arinsal_term::current_reader_group(), dst)
    }

    /// `lookup_list` in reader group `group`, the scheduler id of the caller.
    pub fn lookup_list_at<H: HeapAlloc>(
        &self,
        key: Term,
        group: usize,
        dst: &mut H,
    ) -> Result<Term, EtsError> {
        let keypos = self.keypos();
        match self.storage() {
            Storage::Ordered(root) => Ok(match root.get(&self.common().counters, key, keypos) {
                Some(object) => object.copy_cons(keypos, TREE_DBTERM_OFFSET, dst)?,
                None => Term::NIL,
            }),
            Storage::CATree(tree) => tree.lookup_list(&self.common().counters, key, dst),
            Storage::Hash(storage) => {
                let hash = ets_hash(key);
                if self.table_type() == TableType::Set {
                    return storage.with_objects_hash_at(hash, group, |mut objects| match objects
                        .find(|object| {
                            object.prefix.hvalue() == hash && exact_eq(object.key(keypos), key)
                        }) {
                        Some(object) => object.copy_cons(keypos, HASH_DBTERM_OFFSET, dst),
                        None => Ok(Term::NIL),
                    });
                }
                storage.with_objects_hash_at(hash, group, |objects| {
                    let sizing = objects;
                    let size = sizing
                        .filter(|object| {
                            object.prefix.hvalue() == hash && exact_eq(object.key(keypos), key)
                        })
                        .map(|object| object.alloc_words() + 2)
                        .sum();
                    let mut heap = HeapReservation::new(dst, size);
                    let mut list = Term::NIL;
                    for object in objects {
                        if object.prefix.hvalue() == hash && exact_eq(object.key(keypos), key) {
                            let copied = object.copy_out(keypos, HASH_DBTERM_OFFSET, &mut heap)?;
                            list = TermBuilder::new(&mut heap).cons(copied, list);
                        }
                    }
                    Ok(list)
                })
            }
        }
    }

    /// Copy one matching object directly into the caller's heap.
    pub fn lookup_one<H: HeapAlloc>(
        &self,
        key: Term,
        dst: &mut H,
    ) -> Result<Option<Term>, EtsError> {
        self.lookup_one_at(key, arinsal_term::current_reader_group(), dst)
    }

    /// `lookup_one` in reader group `group`.
    pub fn lookup_one_at<H: HeapAlloc>(
        &self,
        key: Term,
        group: usize,
        dst: &mut H,
    ) -> Result<Option<Term>, EtsError> {
        let keypos = self.keypos();
        match self.storage() {
            Storage::Ordered(root) => root
                .get(&self.common().counters, key, keypos)
                .map(|object| object.copy_out(keypos, TREE_DBTERM_OFFSET, dst))
                .transpose(),
            Storage::CATree(tree) => tree.lookup_one(&self.common().counters, key, dst),
            Storage::Hash(storage) => {
                let hash = ets_hash(key);
                storage.with_objects_hash_at(hash, group, |mut objects| {
                    objects
                        .find(|object| {
                            object.prefix.hvalue() == hash && exact_eq(object.key(keypos), key)
                        })
                        .map(|object| object.copy_out(keypos, HASH_DBTERM_OFFSET, dst))
                        .transpose()
                })
            }
        }
    }

    fn lookup_hashed_into<H: HeapAlloc>(
        &self,
        key: Term,
        hash: u64,
        group: usize,
        dst: &mut H,
        objects: &mut Vec<Term>,
    ) -> Result<(), EtsError> {
        let keypos = self.keypos();
        match self.storage() {
            Storage::Ordered(root) => {
                if let Some(object) = root.get(&self.common().counters, key, keypos) {
                    objects.push(object.copy_out(keypos, TREE_DBTERM_OFFSET, dst)?);
                }
            }
            Storage::CATree(tree) => {
                objects.extend(tree.lookup(&self.common().counters, key, dst)?)
            }
            Storage::Hash(storage) => {
                let first = objects.len();
                storage.with_objects_hash_at(hash, group, |bucket| {
                    for object in bucket {
                        if object.prefix.hvalue() == hash && exact_eq(object.key(keypos), key) {
                            objects.push(object.copy_out(keypos, HASH_DBTERM_OFFSET, dst)?);
                        }
                    }
                    Ok::<_, EtsError>(())
                })?;
                objects[first..].reverse();
            }
        }
        Ok(())
    }

    /// Check whether a key is present.
    pub fn member(&self, key: Term) -> bool {
        self.member_at(key, arinsal_term::current_reader_group())
    }

    /// `member` in reader group `group`, the scheduler id of the caller.
    pub fn member_at(&self, key: Term, group: usize) -> bool {
        self.member_hashed(key, ets_hash(key), group)
    }

    fn member_hashed(&self, key: Term, hash: u64, group: usize) -> bool {
        let keypos = self.keypos();
        match self.storage() {
            Storage::Ordered(root) => root.get(&self.common().counters, key, keypos).is_some(),
            Storage::Hash(storage) => storage.with_objects_hash_at(hash, group, |objects| {
                objects.into_iter().any(|object| {
                    object.prefix.hvalue() == hash && exact_eq(object.key(keypos), key)
                })
            }),
            Storage::CATree(tree) => tree.member(&self.common().counters, key),
        }
    }

    /// Copy tuple element(s) at a key; bag tables may produce several results.
    pub fn lookup_element<H: HeapAlloc>(
        &self,
        key: Term,
        position: usize,
        dst: &mut H,
    ) -> Result<Vec<Term>, EtsError> {
        if position == 0 {
            return Err(EtsError::BadArg);
        }
        let mut found = Vec::new();
        let count = self.try_for_matching(key, |object| {
            let offset = if self.table_type() == TableType::OrderedSet {
                TREE_DBTERM_OFFSET
            } else {
                HASH_DBTERM_OFFSET
            };
            found.push(object.copy_element_out(position - 1, offset, dst)?);
            Ok(())
        })?;
        if count == 0 {
            // Port of erts/emulator/beam/erl_db.c (DB_ERROR_BADKEY), OTP-29.1.1.
            return Err(EtsError::BadArgCause(arinsal_term::atoms::BADKEY));
        }
        // Hash buckets are traversed newest-first; `lookup/2` reverses that
        // order before returning bag entries, and `lookup_element/3` must do
        // the same so callers observe the same clause order.
        if matches!(self.storage(), Storage::Hash(_)) {
            found.reverse();
        }
        Ok(found)
    }

    /// Copy the element at `position` of every object at a key as an ETS result list, consing
    /// straight onto the caller's heap.
    // Port of erts/emulator/beam/erl_db_hash.c (db_get_element_array), OTP-29.1.1: the bucket
    // chain is walked in order and each element is consed in front, which is the reversed chain
    // order `lookup_element` returns for bags.
    pub fn lookup_element_list<H: HeapAlloc>(
        &self,
        key: Term,
        position: usize,
        dst: &mut H,
    ) -> Result<Term, EtsError> {
        self.lookup_element_list_at(key, position, arinsal_term::current_reader_group(), dst)
    }

    /// `lookup_element_list` in reader group `group`.
    pub fn lookup_element_list_at<H: HeapAlloc>(
        &self,
        key: Term,
        position: usize,
        group: usize,
        dst: &mut H,
    ) -> Result<Term, EtsError> {
        if position == 0 {
            return Err(EtsError::BadArg);
        }
        let Storage::Hash(storage) = self.storage() else {
            let values = self.lookup_element(key, position, dst)?;
            return Ok(TermBuilder::new(dst).list_from_iter(values)?);
        };
        let hash = ets_hash(key);
        let mut list = Term::NIL;
        let mut found = false;
        storage.with_objects_hash_at(hash, group, |objects| {
            for object in objects {
                if object.prefix.hvalue() == hash && exact_eq(object.key(self.keypos()), key) {
                    found = true;
                    let element = object.copy_element_out(position - 1, HASH_DBTERM_OFFSET, dst)?;
                    list = TermBuilder::new(dst).cons(element, list);
                }
            }
            Ok::<_, EtsError>(())
        })?;
        if found {
            Ok(list)
        } else {
            // Port of erts/emulator/beam/erl_db.c (DB_ERROR_BADKEY), OTP-29.1.1.
            Err(EtsError::BadArgCause(arinsal_term::atoms::BADKEY))
        }
    }

    /// Copy one element from a set-like table without building an object list.
    ///
    /// Port of erts/emulator/beam/erl_db.c, OTP-29.1.1.
    pub fn lookup_element_one<H: HeapAlloc>(
        &self,
        key: Term,
        position: usize,
        dst: &mut H,
    ) -> Result<Term, EtsError> {
        self.lookup_element_one_at(key, position, arinsal_term::current_reader_group(), dst)
    }

    /// `lookup_element_one` in reader group `group`.
    pub fn lookup_element_one_at<H: HeapAlloc>(
        &self,
        key: Term,
        position: usize,
        group: usize,
        dst: &mut H,
    ) -> Result<Term, EtsError> {
        if position == 0 {
            return Err(EtsError::BadArg);
        }
        match self.storage() {
            Storage::Hash(storage) => {
                let hash = ets_hash(key);
                storage.with_objects_hash_at(hash, group, |mut objects| {
                    objects
                        .find(|object| {
                            object.prefix.hvalue() == hash
                                && exact_eq(object.key(self.keypos()), key)
                        })
                        .ok_or(EtsError::BadArgCause(arinsal_term::atoms::BADKEY))?
                        .copy_element_out(position - 1, HASH_DBTERM_OFFSET, dst)
                })
            }
            Storage::Ordered(root) => root
                .get(&self.common().counters, key, self.keypos())
                .ok_or(EtsError::BadArgCause(arinsal_term::atoms::BADKEY))?
                .copy_element_out(position - 1, TREE_DBTERM_OFFSET, dst),
            Storage::CATree(tree) => {
                tree.lookup_element(&self.common().counters, key, position - 1, dst)
            }
        }
    }

    /// Copy tuple element(s), or return a copied default when the key is absent.
    pub fn lookup_element_default<H: HeapAlloc>(
        &self,
        key: Term,
        position: usize,
        default: Term,
        dst: &mut H,
    ) -> Result<ElementLookup, EtsError> {
        if position == 0 {
            return Err(EtsError::BadArg);
        }
        if !self.member(key) {
            return Ok(ElementLookup::Default(copy_term(default, dst)?));
        }
        Ok(ElementLookup::Values(
            self.lookup_element(key, position, dst)?,
        ))
    }
}

impl TableWriteGuard<'_> {
    /// Delete all objects at a key under the exclusive table lock.
    pub fn delete_key(&mut self, key: Term) {
        let counters = &self.common().counters;
        let fixed = self.is_fixed();
        let keypos = self.keypos();
        match self.storage_mut() {
            StorageMut::Ordered(root) => {
                root.remove_matching(counters, key, keypos, |_| true);
            }
            StorageMut::CATree(tree) => tree.delete(counters, key),
            StorageMut::Hash(storage) => {
                storage.delete_key_exclusive(counters, key, ets_hash(key), keypos, fixed)
            }
        }
    }

    /// Delete an exact object, including duplicate copies for `duplicate_bag`.
    pub fn delete_object(&mut self, object: Term) -> Result<(), EtsError> {
        let counters = &self.common().counters;
        let keypos = self.keypos();
        let key = key_of(object, keypos)?;
        let fixed = self.is_fixed();
        let table_type = self.table_type();
        match self.storage_mut() {
            StorageMut::Ordered(root) => {
                root.remove_matching(counters, key, keypos, |found| {
                    found.exact_eq_input(object, keypos, TREE_DBTERM_OFFSET)
                });
            }
            StorageMut::CATree(tree) => tree.delete_object(counters, key, object),
            StorageMut::Hash(storage) => storage.delete_object_exclusive(
                counters,
                key,
                ets_hash(key),
                keypos,
                object,
                table_type,
                fixed,
            ),
        }
        Ok(())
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

    /// Create the count holder before the first deletion slice, while holding LCK_WRITE.
    // Port of erts/emulator/beam/erl_db_{hash,tree,catree}.c (db_delete_all_objects_*), OTP-29.1.1.
    pub fn delete_all_objects_holder(&mut self, heap: &mut impl HeapAlloc) -> Term {
        let counters = &self.common().counters;
        let count = match self.storage_mut() {
            StorageMut::Ordered(_) => TreeRoot::count(counters),
            StorageMut::CATree(tree) => return tree.delete_all_objects_holder(heap),
            StorageMut::Hash(storage) => storage.count_items_exclusive(counters),
        };
        TermBuilder::new(heap).int_from_i128(count as i128)
    }

    /// Read the result after the shared deletion has finished.
    // Port of erts/emulator/beam/erl_db.c (ets_internal_delete_all_2), OTP-29.1.1.
    pub fn delete_all_objects_count(
        &self,
        holder: Term,
        heap: &mut impl HeapAlloc,
    ) -> Result<Term, EtsError> {
        match self.storage() {
            Storage::CATree(_) => {
                CATree::delete_all_objects_count(holder, heap).ok_or(EtsError::BadArg)
            }
            Storage::Ordered(_) | Storage::Hash(_) => Ok(holder),
        }
    }

    /// Continue releasing objects, recreating the backend before restoring access.
    // Port of erts/emulator/beam/erl_db.c (delete_all_objects_continue), OTP-29.1.1.
    pub fn delete_all_objects_continue(&mut self, reds: &mut isize) {
        (self.common().meth.db_delete_all_objects)(self, reds)
    }

    /// Remove every object.
    pub fn delete_all_objects(&mut self) {
        self.delete_all_objects_continue(&mut (isize::MAX / 8));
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

impl TableReadGuard<'_> {
    /// Raw first key for runtime table walkers that bypass protection checks.
    ///
    /// Port of erts/emulator/beam/erl_db_hash.c and erl_db_tree.c raw-first,
    /// OTP-29.1.1.
    pub fn raw_first<H: HeapAlloc>(&self, dst: &mut H) -> Result<Option<Term>, EtsError> {
        if let Storage::Hash(storage) = self.storage() {
            return storage
                .raw_first(self.keypos())
                .map(|key| Ok(copy_term(key, dst)?))
                .transpose();
        }
        self.edge(false, dst)
    }

    /// Raw successor key. A hash table accepts pseudo-deleted keys; tree tables share `next`.
    ///
    /// Port of erts/emulator/beam/erl_db_hash.c (db_raw_next_hash), erl_db_tree.c and
    /// erl_db_catree.c, OTP-29.1.1.
    pub fn raw_next<H: HeapAlloc>(&self, key: Term, dst: &mut H) -> Result<Option<Term>, EtsError> {
        if let Storage::Hash(storage) = self.storage() {
            return storage
                .raw_next(key, self.keypos())?
                .map(|key| Ok(copy_term(key, dst)?))
                .transpose();
        }
        // The tree methods use db_next_tree/db_next_catree: a deleted key is not an error.
        self.next(key, dst)
    }

    /// Return ref-counted binary owners retained by objects with this key.
    ///
    /// Port of erts/emulator/beam/erl_db_hash.c and erl_db_tree.c,
    /// OTP-29.1.1.
    pub fn lookup_binary_info<H: HeapAlloc>(
        &self,
        key: Term,
        dst: &mut H,
    ) -> Result<Vec<Term>, EtsError> {
        let mut binaries = Vec::new();
        match self.storage() {
            Storage::Hash(storage) => {
                let hash = ets_hash(key);
                storage.with_raw_objects_hash(hash, |objects| {
                    for object in objects {
                        if object.prefix.hvalue() == hash
                            && exact_eq(object.key(self.keypos()), key)
                        {
                            binaries.extend(object.refc_binaries(dst)?);
                        }
                    }
                    Ok::<_, EtsError>(())
                })?;
            }
            Storage::Ordered(root) => {
                if let Some(object) = root.get(&self.common().counters, key, self.keypos()) {
                    binaries.extend(object.refc_binaries(dst)?);
                }
            }
            Storage::CATree(tree) => {
                binaries = tree.binary_info(key, dst)?;
            }
        }
        Ok(binaries)
    }
}

impl TableWriteGuard<'_> {
    /// Return and remove all objects at a key.
    pub fn take<H: HeapAlloc>(&mut self, key: Term, dst: &mut H) -> Result<Vec<Term>, EtsError> {
        self.take_at(key, arinsal_term::current_reader_group(), dst)
    }

    /// Return and remove all objects at a key in reader group `group`.
    pub fn take_at<H: HeapAlloc>(
        &mut self,
        key: Term,
        group: usize,
        dst: &mut H,
    ) -> Result<Vec<Term>, EtsError> {
        let counters = &self.common().counters;
        let fixed = self.is_fixed();
        let keypos = self.keypos();
        let table_type = self.table_type();
        if let StorageMut::Hash(storage) = self.storage_mut() {
            return storage.take_exclusive(
                counters,
                key,
                ets_hash(key),
                keypos,
                table_type,
                fixed,
                dst,
            );
        }
        let result = self.lookup_at(key, group, dst)?;
        self.delete_key(key);
        Ok(result)
    }
}

impl TableReadGuard<'_> {
    /// Copy the objects at a slot as an ETS list.
    pub fn slot<H: HeapAlloc>(&self, index: usize, dst: &mut H) -> Result<Option<Term>, EtsError> {
        match self.storage() {
            Storage::Ordered(root) => {
                // Port of erts/emulator/beam/erl_db_tree.c (db_slot_tree_common), OTP-29.1.1.
                if index > TreeRoot::count(&self.common().counters) {
                    return Err(EtsError::BadArg);
                }
                if index == TreeRoot::count(&self.common().counters) {
                    return Ok(None);
                }
                match root.slot_search(&self.common().counters, index + 1) {
                    dbterm::SlotSearch::Found(object) => {
                        let object = object.copy_out(self.keypos(), TREE_DBTERM_OFFSET, dst)?;
                        Ok(Some(TermBuilder::new(dst).list_from_iter([object])?))
                    }
                    dbterm::SlotSearch::EndOfTable => Ok(None),
                    dbterm::SlotSearch::Out => Err(EtsError::BadArg),
                }
            }
            Storage::CATree(tree) => {
                let Some(object) = tree.nth(&self.common().counters, index, dst)? else {
                    return Ok(None);
                };
                Ok(Some(TermBuilder::new(dst).list_from_iter([object])?))
            }
            Storage::Hash(storage) => {
                if !storage.is_valid_slot(index) {
                    return Err(EtsError::BadArg);
                }
                if index == storage.nactive() {
                    return Ok(None);
                }
                let mut objects = Vec::new();
                storage.try_with_slot_ordered(index, false, |object, _| {
                    objects.push(object.copy_out(self.keypos(), HASH_DBTERM_OFFSET, dst)?);
                    Ok::<_, EtsError>(())
                })?;
                objects.reverse();
                Ok(Some(TermBuilder::new(dst).list_from_iter(objects)?))
            }
        }
    }

    /// Ordered successor of any key. Hash table traversal is not yet supported.
    // Port of erts/emulator/beam/erl_db_tree.c:665 (db_next_tree) and
    // erts/emulator/beam/erl_db_catree.c:1640 (db_next_catree), OTP-29.1.1.
    pub fn next<H: HeapAlloc>(&self, key: Term, dst: &mut H) -> Result<Option<Term>, EtsError> {
        let Storage::Ordered(root) = self.storage() else {
            if let Storage::CATree(tree) = self.storage() {
                return tree.next(&self.common().counters, key, false, dst);
            }
            return self.hash_next(key, dst);
        };
        Ok(root
            .find_next_prev(&self.common().counters, key, false, self.keypos())
            .map(|object| copy_term(object.key(self.keypos()), dst))
            .transpose()?)
    }

    fn hash_next<H: HeapAlloc>(&self, key: Term, dst: &mut H) -> Result<Option<Term>, EtsError> {
        let Storage::Hash(storage) = self.storage() else {
            unreachable!();
        };
        let keypos = self.keypos();
        let slot = storage.slot_for_key(key);
        let mut found = false;
        let mut next = None;
        storage.try_with_slot_ordered(slot, true, |object, deleted| {
            if !found {
                found = exact_eq(object.key(keypos), key);
            } else if next.is_none() && !deleted && !exact_eq(object.key(keypos), key) {
                next = Some(copy_term(object.key(keypos), dst)?);
            }
            Ok::<_, EtsError>(())
        })?;
        if !found {
            return Err(EtsError::BadArg);
        }
        if let Some(next) = next {
            return Ok(Some(next));
        }
        Ok(storage
            .with_first_from_slot(slot + 1, |object| copy_term(object.key(keypos), dst))
            .transpose()?)
    }

    /// Ordered predecessor of any key.
    // Port of erts/emulator/beam/erl_db_tree.c:740 (db_prev_tree) and
    // erts/emulator/beam/erl_db_catree.c:1704 (db_prev_catree), OTP-29.1.1.
    pub fn prev<H: HeapAlloc>(&self, key: Term, dst: &mut H) -> Result<Option<Term>, EtsError> {
        let Storage::Ordered(root) = self.storage() else {
            if let Storage::CATree(tree) = self.storage() {
                return tree.next(&self.common().counters, key, true, dst);
            }
            return self.hash_next(key, dst);
        };
        Ok(root
            .find_next_prev(&self.common().counters, key, true, self.keypos())
            .map(|object| copy_term(object.key(self.keypos()), dst))
            .transpose()?)
    }

    /// First or last key in an ordered table.
    pub fn edge<H: HeapAlloc>(&self, last: bool, dst: &mut H) -> Result<Option<Term>, EtsError> {
        let Storage::Ordered(root) = self.storage() else {
            if let Storage::CATree(tree) = self.storage() {
                return tree.edge(&self.common().counters, last, dst);
            }
            let Storage::Hash(storage) = self.storage() else {
                unreachable!();
            };
            return Ok(storage
                .with_first_from_slot(0, |object| copy_term(object.key(self.keypos()), dst))
                .transpose()?);
        };
        root.edge(&self.common().counters, last)
            .map(|object| Ok(copy_term(object.key(self.keypos()), dst)?))
            .transpose()
    }

    /// Return the first or last key together with its objects.
    pub fn edge_lookup<H: HeapAlloc>(
        &self,
        last: bool,
        dst: &mut H,
    ) -> Result<Option<(Term, Vec<Term>)>, EtsError> {
        let Some(key) = self.edge(last, dst)? else {
            return Ok(None);
        };
        Ok(Some((key, self.lookup(key, dst)?)))
    }

    /// Return the ordered successor or predecessor and its objects.
    pub fn adjacent_lookup<H: HeapAlloc>(
        &self,
        key: Term,
        previous: bool,
        dst: &mut H,
    ) -> Result<Option<(Term, Vec<Term>)>, EtsError> {
        let found = if previous {
            self.prev(key, dst)?
        } else {
            self.next(key, dst)?
        };
        let Some(found) = found else {
            return Ok(None);
        };
        Ok(Some((found, self.lookup(found, dst)?)))
    }

    /// Copy all table objects. Hash table order is unspecified.
    pub fn tab2list<H: HeapAlloc>(&self, dst: &mut H) -> Result<Vec<Term>, EtsError> {
        if let Storage::CATree(tree) = self.storage() {
            return tree.walk(&self.common().counters, false, dst);
        }
        if let Storage::Hash(storage) = self.storage() {
            // Port of erts/emulator/beam/erl_db_hash.c (db_select_chunk_hash),
            // reached by ets:tab2list/1 through ets:match_object/2.
            let mut objects = Vec::new();
            storage.try_for_each_value(|object| {
                objects.push(object.copy_out(self.keypos(), HASH_DBTERM_OFFSET, dst)?);
                Ok::<_, EtsError>(())
            })?;
            objects.reverse();
            return Ok(objects);
        }
        match self.storage() {
            Storage::Ordered(root) => {
                let mut objects = Vec::new();
                Node::walk_each(root.link(), &mut |object| {
                    objects.push(object.copy_out(self.keypos(), TREE_DBTERM_OFFSET, dst)?);
                    Ok(())
                })?;
                Ok(objects)
            }
            Storage::CATree(_) | Storage::Hash(_) => unreachable!("storage handled above"),
        }
    }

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
        if self.release_fixation(common, pid, process)?
            && let StorageMut::Hash(storage) = self.storage_mut()
        {
            let fixed = &common.fix_count;
            storage.unfix(counters, || fixed.load(AtomicOrdering::Acquire) != 0);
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
        let Storage::Hash(hash) = table.storage() else {
            return Ok(());
        };
        if !table.is_fixed() && hash.has_fixed_deletions() {
            if !table.common().is_thread_safe.get() {
                table.unfix_hash();
            } else {
                let mut table = table.unlock_and_write();
                if !table.is_busy() && !table.is_detached() {
                    let fixed = &table.common().fix_count;
                    let counters = &table.common().counters;
                    let StorageMut::Hash(hash) = table.storage_mut() else {
                        unreachable!("the table type cannot change while unfixing it");
                    };
                    hash.unfix(counters, || fixed.load(AtomicOrdering::Acquire) != 0);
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
        if let Storage::Hash(storage) = self.storage() {
            hash::HashTableWrite::FineLocked(
                storage,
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
        if !self.is_fixed()
            && let StorageMut::Hash(storage) = self.storage_mut()
        {
            let fixed_count = &common.fix_count;
            storage.unfix(counters, || fixed_count.load(AtomicOrdering::Acquire) != 0);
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
        match self.storage_mut() {
            StorageMut::Hash(storage) => {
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
            StorageMut::Ordered(root) => {
                let Some(mut handle) = root.db_lookup_dbterm(counters, key, default, tb, heap)?
                else {
                    return Ok(false);
                };
                let result = update_element_record(handle.record(), updates, tb);
                handle
                    .db_finalize_dbterm(result.is_ok(), tb)
                    .and(result)
                    .map(|()| true)
            }
            StorageMut::CATree(tree) => {
                update_element_catree(tree, counters, key, updates, default, tb, heap)
            }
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
        match (self.storage(), tb.table_type()) {
            (Storage::Hash(storage), TableType::Set) => {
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
            (Storage::CATree(tree), TableType::OrderedSet) => update_element_catree(
                tree,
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

    /// Return and remove all objects at a key while holding its write stripe.
    pub fn take_shared<H: HeapAlloc>(&self, key: Term, dst: &mut H) -> Result<Vec<Term>, EtsError> {
        let Storage::Hash(storage) = self.storage() else {
            return Err(EtsError::BadArg);
        };
        storage.take_shared(
            &self.common().counters,
            key,
            ets_hash(key),
            self.keypos(),
            self.table_type(),
            (&self.common().fix_count, self.hash_resize_state()),
            dst,
        )
    }
}

impl TableWriteGuard<'_> {
    /// Atomically apply counter operations to a set tuple. The VM chooses the return shape.
    pub fn update_counter<H: HeapAlloc>(
        &mut self,
        key: Term,
        operations: &[CounterOp],
        default: Option<Term>,
        dst: &mut H,
    ) -> Result<Vec<Term>, EtsError> {
        let mut converted = Vec::with_capacity(operations.len());
        for operation in operations {
            let mut builder = TermBuilder::new(&mut *dst);
            let increment = builder.int_from_i64(operation.increment);
            let threshold = if let Some((threshold, reset)) = operation.threshold {
                Some((builder.int_from_i64(threshold), builder.int_from_i64(reset)))
            } else {
                None
            };
            converted.push(Some(BigCounterOp {
                position: operation.position,
                increment,
                threshold,
            }));
        }
        self.update_counter_big(key, &converted, default, dst)
            .map(smallvec::SmallVec::into_vec)
    }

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
        match self.storage_mut() {
            StorageMut::Hash(storage) => {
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
            StorageMut::Ordered(root) => {
                let mut handle = root
                    .db_lookup_dbterm(counters, key, default, tb, dst)?
                    .ok_or(EtsError::BadArgCause(arinsal_term::atoms::BADKEY))?;
                let result =
                    update_counter_record(handle.record(), tb, operations, return_list, dst);
                handle.db_finalize_dbterm(result.is_ok(), tb).and(result)
            }
            StorageMut::CATree(tree) => update_counter_catree(
                tree,
                counters,
                key,
                operations,
                return_list,
                default,
                tb,
                dst,
            ),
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
    ) -> Result<(Self, &'static DbTable), EtsError> {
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
            .store(Some(table));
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

/// The backend operations a table reaches through `tb->common.meth`.
// Port of erts/emulator/beam/erl_db_util.h (DbTableMethod), OTP-29.1.1.
pub(in crate::db) struct DbTableMethod {
    /// Build the backend member in the allocated table.
    pub(in crate::db) db_create:
        fn(&mut std::mem::MaybeUninit<raw::DbTableSuffix>, &DbTableCommon, &DbCreate),
    /// `db_delete_all_objects(.., DELETE_ALL_OBJECTS_CONTINUE ..)` under the write lock.
    pub(in crate::db) db_delete_all_objects: fn(&mut TableWriteGuard<'_>, &mut isize),
    /// `db_free_table_continue` under the write lock.
    pub(in crate::db) db_free_table_continue: fn(&mut TableWriteGuard<'_>, &mut isize),
}

/// `db_hash`.
// Port of erts/emulator/beam/erl_db_hash.c (db_hash), OTP-29.1.1.
pub(in crate::db) static DB_HASH: DbTableMethod = DbTableMethod {
    db_create: raw::DbTableSuffix::db_create_hash,
    db_delete_all_objects: db_delete_all_objects_hash,
    db_free_table_continue: db_free_table_continue_hash,
};

/// `db_tree`.
// Port of erts/emulator/beam/erl_db_tree.c (db_tree), OTP-29.1.1.
pub(in crate::db) static DB_TREE: DbTableMethod = DbTableMethod {
    db_create: raw::DbTableSuffix::db_create_tree,
    db_delete_all_objects: db_delete_all_objects_tree,
    db_free_table_continue: db_free_table_continue_tree,
};

/// `db_catree`.
// Port of erts/emulator/beam/erl_db_catree.c (db_catree), OTP-29.1.1.
pub(in crate::db) static DB_CATREE: DbTableMethod = DbTableMethod {
    db_create: raw::DbTableSuffix::db_create_catree,
    db_delete_all_objects: db_delete_all_objects_catree,
    db_free_table_continue: db_free_table_continue_catree,
};

// Port of erts/emulator/beam/erl_db_hash.c (db_free_table_continue_hash), OTP-29.1.1.
fn db_free_table_continue_hash(tb: &mut TableWriteGuard<'_>, reds: &mut isize) {
    let counters = &tb.common().counters;
    let StorageMut::Hash(storage) = tb.storage_mut() else {
        unreachable!("db_hash method on a hash table")
    };
    storage.free_table_continue(counters, reds);
    if *reds >= 0 {
        debug_assert_table_memory(tb, &[0]);
    }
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

// Port of erts/emulator/beam/erl_db_tree.c (db_free_table_continue_tree), OTP-29.1.1.
fn db_free_table_continue_tree(tb: &mut TableWriteGuard<'_>, reds: &mut isize) {
    let counters = &tb.common().counters;
    let StorageMut::Ordered(root) = tb.storage_mut() else {
        unreachable!("db_tree method on a tree table")
    };
    root.free_table_continue(counters, reds);
    if *reds >= 0 {
        debug_assert_table_memory(tb, &[0, raw::SIZEOF_DB_FIXATION]);
    }
}

// Port of erts/emulator/beam/erl_db_catree.c (db_free_table_continue_catree), OTP-29.1.1.
fn db_free_table_continue_catree(tb: &mut TableWriteGuard<'_>, reds: &mut isize) {
    let counters = &tb.common().counters;
    let StorageMut::CATree(tree) = tb.storage_mut() else {
        unreachable!("db_catree method on a CA tree table")
    };
    tree.free_table_continue(counters, reds);
}

// Port of erts/emulator/beam/erl_db_hash.c (db_delete_all_objects_hash), OTP-29.1.1.
fn db_delete_all_objects_hash(tb: &mut TableWriteGuard<'_>, reds: &mut isize) {
    let counters = &tb.common().counters;
    let fixed = tb.is_fixed();
    let write_concurrency = tb.write_concurrency();
    let read_concurrency = tb.read_concurrency();
    let resize_state = tb.hash_resize_state();
    let StorageMut::Hash(storage) = tb.storage_mut() else {
        unreachable!("db_hash method on a hash table")
    };
    storage.delete_all_objects_continue(
        counters,
        reds,
        fixed,
        write_concurrency,
        read_concurrency,
        resize_state,
    );
}

// Port of erts/emulator/beam/erl_db_tree.c (db_delete_all_objects_tree), OTP-29.1.1.
fn db_delete_all_objects_tree(tb: &mut TableWriteGuard<'_>, reds: &mut isize) {
    let counters = &tb.common().counters;
    let StorageMut::Ordered(root) = tb.storage_mut() else {
        unreachable!("db_tree method on a tree table")
    };
    root.delete_all_objects_continue(counters, reds);
}

// Port of erts/emulator/beam/erl_db_catree.c (db_delete_all_objects_catree), OTP-29.1.1.
fn db_delete_all_objects_catree(tb: &mut TableWriteGuard<'_>, reds: &mut isize) {
    let counters = &tb.common().counters;
    let StorageMut::CATree(tree) = tb.storage_mut() else {
        unreachable!("db_catree method on a CA tree table")
    };
    tree.delete_all_objects_continue(counters, reds);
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
    pub(in crate::db) meth: &'static DbTableMethod,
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
        let StorageMut::Hash(hash) = table.storage_mut() else {
            unreachable!("only hash tables adapt their bucket locks");
        };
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
            builder.list_from_slice(&items).unwrap()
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
        object!("list", true, |b| b
            .list_from_slice(&[Term::small(1).unwrap(), Term::small(2).unwrap()])
            .unwrap());
        object!("float", true, |b| b.float(1.5));
        object!("bignum", true, |b| b.int_from_i128(1 << 100));
        object!("heap binary", true, |b| b.binary(b"abc").unwrap());
        object!("refc binary", true, |b| b.binary(&[7u8; 200]).unwrap());
        object!("ordinary reference", true, |b| b.local_ref([1, 2, 3]));
        object!("flatmap", true, |b| {
            let inner = b.tuple(&[Term::small(5).unwrap()]).unwrap();
            b.flatmap_from_pairs(&[(Term::small(1).unwrap(), inner)])
                .unwrap()
        });
        object!("nested", true, |b| {
            let inner = b.tuple(&[Term::small(5).unwrap(), Term::NIL]).unwrap();
            let list = b
                .list_from_slice(&[inner, Term::small(9).unwrap()])
                .unwrap();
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
