//! VM-independent ETS storage. The VM owns access checks and process lifecycle.
// Port of erts/emulator/beam/erl_db.c, OTP-29.1.1.
#[cfg(test)]
use arinsal_term_test_symbols as _;

/// The counters of an `ets:info` snapshot: `ERTS_DB_TABLE_NITEMS_COUNTER_ID` and the memory of
/// the table in words (`ERTS_DB_TABLE_MEM_COUNTER_ID` includes rows and table-owned miscellaneous
/// allocations; the fixed table structure is added from its layout).
#[derive(Clone, Copy, Debug)]
pub struct CounterValues {
    /// Number of objects.
    pub size: isize,
    /// Words of memory.
    pub memory_words: usize,
}

/// `ERTS_DB_TABLE_NITEMS_COUNTER_ID` (erl_db_util.h).
pub const NITEMS_COUNTER_ID: usize = 0;
/// `ERTS_DB_TABLE_MEM_COUNTER_ID` (erl_db_util.h).
pub const MEM_COUNTER_ID: usize = 1;
/// Machine words in one `DbFixation` allocation on the supported 64-bit targets.
const FIXATION_SIZE_WORDS: isize = 9;
mod catree;
mod dbterm;
pub mod flxctr;
mod hash;
mod hash_select;
mod sched_tables;
pub use sched_tables::{EtsAllCursor, SchedulerTables};
pub mod match_spec;
pub use hash_select::{
    Chunk, HASH_SELECT_ITERATIONS, HashScanEnd, IterSafety, SavedMatches, SelectModify,
};
pub mod raw;
pub use raw::init_db;
pub mod rwmtx;
mod tree;
mod tree_select;
#[cfg(test)]
use arinsal_drv as _;
use catree::CATree;
#[cfg(test)]
use dbterm::TreePrefix;
pub(crate) use dbterm::{
    DbTerm, HashDbTerm, HashPrefix, PlainDbTerm, Prefix, StoredTerm, TreeDbTerm,
};
use tree::{InsertResult, Node, TreeRoot};
pub use tree_select::{
    SavedKey, ScanPosition, TREE_SELECT_ITERATIONS, TreeModifyEnd, TreeScanEnd, past_end_condition,
};

use arinsal_arith::{ArithError, big};
use arinsal_term::{
    Atom, HeapAlloc, HeapReservation, Identity, MagicBin, Node as TermNode, Term, TermBuilder,
    TermError, TermKind, VecHeap, binary_owner, cmp, copy_term, exact_eq, global_atoms,
    term_sequence,
};
use raw::update_counter_record;
use std::collections::HashMap;
use std::ptr::NonNull;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};

use hash::{HashGarbage, HashStorage, SourceInsertOptions, ets_hash};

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

    fn from_table_lock(table: Arc<TableLock>) -> Self {
        Self(SharedTable(table.btid.clone()))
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
    pub fn term_table(term: Term) -> Result<NonNull<TableLock>, EtsError> {
        term.with_magic_payload::<TableReference, _>(|reference| {
            reference.table.pointer().ok_or(EtsError::NoTable)
        })
        .unwrap_or(Err(EtsError::BadArgCause("type")))
    }

    /// Whether a magic reference has the table tid destructor, including after deletion.
    // Port of erts/emulator/beam/erl_db.c (`tid2tab` destructor check), OTP-29.1.1.
    pub fn is_reference(term: Term) -> bool {
        term.with_magic_payload::<TableReference, _>(|_| ())
            .is_some()
    }

    /// Use the table pointer retained by this handle for one table operation.
    pub fn with_table_lock<R>(&self, use_table: impl FnOnce(&TableLock) -> R) -> Option<R> {
        self.0.table_ref().map(use_table)
    }

    /// Take this live table's write lock (`db_lock(tb, LCK_WRITE)`).
    // Port of erts/emulator/beam/erl_db.c (`db_lock`), OTP-29.1.1.
    pub fn lock_write(&self) -> Result<TableWriteGuard<'_, Table>, EtsError> {
        let table = self.0.table_ref().ok_or(EtsError::NoTable)?;
        let table = table.write();
        if table.is_detached() {
            return Err(EtsError::NoTable);
        }
        Ok(table)
    }
}

/// A direct table identity held at the head of an owner's ETS list.
///
/// The PSD list stores the `DbTable *` itself in erts. This handle retains that table allocation
/// directly while Rust code works with the list under the owner's STATUS lock.
// Port of erts/emulator/beam/erl_db.c (`save_owned_table`, `delete_owned_table`), OTP-29.1.1.
#[derive(Clone)]
pub struct OwnedTable(Arc<TableLock>);

impl OwnedTable {
    /// The direct table pointer stored in `ERTS_PSD_ETS_OWNED_TABLES`.
    // Port of erts/emulator/beam/erl_db.c (`erts_db_process_exiting`), OTP-29.1.1.
    pub fn address(&self) -> usize {
        Arc::as_ptr(&self.0) as usize
    }

    /// Recover the table's magic identity while the table is live.
    // Port of erts/emulator/beam/erl_db.c (`GET_OWNED_TABLE`, `tid2tab`), OTP-29.1.1.
    pub fn tid(&self) -> Tid {
        Tid::from_table_lock(Arc::clone(&self.0))
    }

    pub(crate) fn from_arc(table: Arc<TableLock>) -> Self {
        Self(table)
    }

    /// The table allocation retained by the owner list (erl_db.c `GET_OWNED_TABLE`).
    pub fn table(&self) -> &TableLock {
        &self.0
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
const DB_BUSY: u32 = 1 << 12;
const DB_PROTECTION: u32 = DB_PRIVATE | DB_PROTECTED | DB_PUBLIC;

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
    pub fn normalize_erts_lock_flags(&mut self) -> Result<(), EtsError> {
        if self.table_type == TableType::OrderedSet
            && matches!(self.write_concurrency, WriteConcurrency::Fixed(_))
        {
            // ets_new_2 rejects explicit hash lock granularity for either tree method.
            return Err(EtsError::BadArg);
        }
        if self.protection == Protection::Private {
            self.read_concurrency = false;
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
    BadArgCause(&'static str),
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

/// One `select/3`, `match/3`, or `match_object/3` page.
pub struct SelectBatch {
    /// Results in the order returned by ETS.
    pub rows: Vec<Term>,
    /// State for the next page, or `None` for `$end_of_table`.
    pub continuation: Option<SelectContinuation>,
}

/// Owned selection state that survives table writes between pages.
pub struct SelectContinuation {
    tid: Tid,
    program_ref: Term,
    limit: usize,
    reverse: bool,
    last_key: Option<Term>,
    end_condition: Term,
    slot: usize,
    rest: Vec<Term>,
    started: bool,
    _heap: VecHeap,
}

/// Partial `select_count` result after a bounded traversal cycle.
pub struct CountBatch {
    /// Number of selected objects so far.
    pub count: usize,
    /// State for the next traversal cycle.
    pub continuation: Option<CountContinuation>,
}

/// Owned internal `select_count` trap continuation.
pub struct CountContinuation {
    tid: Tid,
    program_ref: Term,
    total: usize,
    last_key: Option<Term>,
    slot: Option<usize>,
    end_condition: Term,
    _heap: VecHeap,
}

impl CountContinuation {
    /// Encode the OTP 29 ordered or hash 5-tuple trap continuation.
    pub fn to_term<H: HeapAlloc>(&self, table: &Table, dst: &mut H) -> Result<Term, EtsError> {
        if self.tid != table.tid() {
            return Err(EtsError::BadArg);
        }
        let tid = table.tid_term(dst)?;
        let program = copy_term(self.program_ref, dst)?;
        let total = TermBuilder::new(dst).int_from_i128(self.total as i128);
        if table.options.table_type == TableType::OrderedSet {
            let key = copy_term(self.last_key.ok_or(EtsError::BadArg)?, dst)?;
            let end_condition = copy_term(self.end_condition, dst)?;
            Ok(TermBuilder::new(dst).tuple(&[tid, key, end_condition, program, total])?)
        } else {
            let slot = self
                .slot
                .and_then(|slot| Term::small(slot as i64))
                .ok_or(EtsError::BadArg)?;
            Ok(TermBuilder::new(dst).tuple(&[
                tid,
                slot,
                program,
                total,
                Term::small(0).unwrap(),
            ])?)
        }
    }

    /// Decode and validate an internal `select_count` continuation.
    pub fn from_term(
        table: &Table,
        program: &match_spec::MatchProgram,
        term: Term,
    ) -> Result<Self, EtsError> {
        // SAFETY: the caller retains the source continuation heap during this copy.
        let tuple = unsafe { term.tuple_ref() }.ok_or(EtsError::BadArg)?;
        let parts = tuple.iter().collect::<Vec<_>>();
        let ordered = table.options.table_type == TableType::OrderedSet;
        if parts.len() != 5
            || Tid::from_term(parts[0]) != Some(table.tid())
            || !program.matches_reference(parts[if ordered { 3 } else { 2 }])
        {
            return Err(EtsError::BadArg);
        }
        let total = integer_value(parts[if ordered { 4 } else { 3 }])
            .and_then(big::to_u64)
            .and_then(|value| usize::try_from(value).ok())
            .ok_or(EtsError::BadArg)?;
        let mut heap = VecHeap::new();
        let program_ref = copy_term(parts[if ordered { 3 } else { 2 }], &mut heap)?;
        let (last_key, slot, end_condition) = if ordered {
            (
                Some(copy_term(parts[1], &mut heap)?),
                None,
                copy_term(parts[2], &mut heap)?,
            )
        } else {
            let slot = parts[1].as_small().ok_or(EtsError::BadArg)?;
            if slot < 0 || parts[4].as_small().is_none() {
                return Err(EtsError::BadArg);
            }
            (None, Some(slot as usize), Term::NIL)
        };
        Ok(Self {
            tid: table.tid(),
            program_ref,
            total,
            last_key,
            slot,
            end_condition,
            _heap: heap,
        })
    }
}

impl SelectContinuation {
    /// Encode the OTP 29 ordered 8-tuple or hash 6-tuple continuation.
    pub fn to_term<H: HeapAlloc>(&self, table: &Table, dst: &mut H) -> Result<Term, EtsError> {
        if self.tid != table.tid() {
            return Err(EtsError::BadArg);
        }
        let tid = table.tid_term(dst)?;
        let program = copy_term(self.program_ref, dst)?;
        let limit = Term::small(self.limit as i64).ok_or(EtsError::BadArg)?;
        if table.options.table_type == TableType::OrderedSet {
            let key = copy_term(self.last_key.ok_or(EtsError::BadArg)?, dst)?;
            let end_condition = copy_term(self.end_condition, dst)?;
            Ok(TermBuilder::new(dst).tuple(&[
                tid,
                key,
                end_condition,
                limit,
                program,
                Term::NIL,
                Term::small(self.reverse as i64).unwrap(),
                Term::small(0).unwrap(),
            ])?)
        } else {
            let rest = self
                .rest
                .iter()
                .map(|&row| copy_term(row, dst))
                .collect::<Result<Vec<_>, _>>()?;
            let rest_len = Term::small(rest.len() as i64).ok_or(EtsError::BadArg)?;
            let rest = TermBuilder::new(dst).list_from_iter(rest)?;
            let slot = Term::small(if self.slot == usize::MAX {
                -1
            } else {
                self.slot as i64
            })
            .ok_or(EtsError::BadArg)?;
            Ok(TermBuilder::new(dst).tuple(&[tid, slot, limit, program, rest, rest_len])?)
        }
    }

    /// Decode a user continuation, validating its table and compiled program.
    pub fn from_term(
        table: &Table,
        program: &match_spec::MatchProgram,
        term: Term,
    ) -> Result<Self, EtsError> {
        // SAFETY: the caller retains the source term heap through this copy.
        let tuple = unsafe { term.tuple_ref() }.ok_or(EtsError::BadArg)?;
        let parts = tuple.iter().collect::<Vec<_>>();
        if Tid::from_term(*parts.first().ok_or(EtsError::BadArg)?) != Some(table.tid()) {
            return Err(EtsError::BadArg);
        }
        let ordered = table.options.table_type == TableType::OrderedSet;
        if parts.len() != if ordered { 8 } else { 6 }
            || !program.matches_reference(parts[if ordered { 4 } else { 3 }])
        {
            return Err(EtsError::BadArg);
        }
        let limit = parts[if ordered { 3 } else { 2 }]
            .as_small()
            .ok_or(EtsError::BadArg)?;
        if limit <= 0 {
            return Err(EtsError::BadArg);
        }
        let mut heap = VecHeap::new();
        let program_ref = copy_term(parts[if ordered { 4 } else { 3 }], &mut heap)?;
        let (last_key, slot, rest, reverse) = if ordered {
            let reverse = parts[6].as_small().ok_or(EtsError::BadArg)?;
            if !matches!(reverse, 0 | 1) || parts[7].as_small() != Some(0) || parts[5] != Term::NIL
            {
                return Err(EtsError::BadArg);
            }
            (
                Some(copy_term(parts[1], &mut heap)?),
                0,
                Vec::new(),
                reverse == 1,
            )
        } else {
            let slot = parts[1].as_small().ok_or(EtsError::BadArg)?;
            let rest_len = parts[5].as_small().ok_or(EtsError::BadArg)?;
            if slot < -1 || rest_len < 0 {
                return Err(EtsError::BadArg);
            }
            let mut rest = Vec::new();
            let mut list = parts[4];
            while list != Term::NIL {
                // SAFETY: the caller retains the continuation term heap.
                let (head, tail) = unsafe { list.cons_ref() }.ok_or(EtsError::BadArg)?;
                rest.push(copy_term(head, &mut heap)?);
                list = tail;
            }
            if rest.len() != rest_len as usize {
                return Err(EtsError::BadArg);
            }
            (
                None,
                if slot == -1 {
                    usize::MAX
                } else {
                    slot as usize
                },
                rest,
                false,
            )
        };
        Ok(Self {
            tid: table.tid(),
            program_ref,
            limit: limit as usize,
            reverse,
            last_key,
            end_condition: if ordered {
                copy_term(parts[2], &mut heap)?
            } else {
                Term::NIL
            },
            slot,
            rest,
            started: true,
            _heap: heap,
        })
    }
}

impl From<TermError> for EtsError {
    fn from(value: TermError) -> Self {
        Self::Term(value)
    }
}

fn integer_value(term: Term) -> Option<Term> {
    (term.as_small().is_some() || term.bignum_digit_count().is_some()).then_some(term)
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

/// Whether `bytes` holds only terms [`decode_ets_fast`] builds, as one complete term.
fn ets_fast_supported(bytes: &[u8]) -> bool {
    fn be(bytes: &[u8], pos: usize, count: usize) -> Option<usize> {
        bytes
            .get(pos..pos + count)?
            .iter()
            .try_fold(0_usize, |acc, byte| {
                acc.checked_mul(256)?.checked_add(usize::from(*byte))
            })
    }
    fn scan(bytes: &[u8], pos: &mut usize, depth: u32) -> Option<()> {
        if depth > 256 {
            return None;
        }
        let tag = *bytes.get(*pos)?;
        *pos += 1;
        match tag {
            97 => *pos += 1,
            98 => *pos += 4,
            70 => *pos += 8,
            b'I' => *pos += 2,
            b'K' => *pos += 3,
            106 => {}
            104 => {
                let arity = be(bytes, *pos, 1)?;
                *pos += 1;
                for _ in 0..arity {
                    scan(bytes, pos, depth + 1)?;
                }
            }
            105 => {
                let arity = be(bytes, *pos, 4)?;
                *pos += 4;
                for _ in 0..arity {
                    scan(bytes, pos, depth + 1)?;
                }
            }
            107 => {
                let len = be(bytes, *pos, 2)?;
                *pos += 2 + len;
            }
            108 => {
                let count = be(bytes, *pos, 4)?;
                *pos += 4;
                for _ in 0..count {
                    scan(bytes, pos, depth + 1)?;
                }
                scan(bytes, pos, depth + 1)?;
            }
            109 => {
                let len = be(bytes, *pos, 4)?;
                *pos += 4 + len;
            }
            88 => {
                // Local pid: marker, id, serial, zeroed creation.
                if *bytes.get(*pos)? != 106 {
                    return None;
                }
                *pos += 13;
            }
            90 => {
                let count = be(bytes, *pos, 2)?;
                if count != 3 || *bytes.get(*pos + 2)? != 106 {
                    return None;
                }
                *pos += 2 + 1 + 4 + 4 * count;
            }
            _ => return None,
        }
        (*pos <= bytes.len()).then_some(())
    }
    let mut pos = 0;
    scan(bytes, &mut pos, 0).is_some() && pos == bytes.len()
}

/// Build one ETS-external element straight on `dst`, for the common term shapes (integers,
/// atoms, floats, binaries, strings, lists, tuples, local pids and references). `bytes`
/// must have passed [`ets_fast_supported`].
// Port of erts/emulator/beam/external.c (dec_term, the arms for these tags with the
// ETS local-atom extension), OTP-29.1.1.
fn decode_ets_fast<H: HeapAlloc>(bytes: &[u8], dst: &mut H) -> Result<Term, EtsError> {
    fn be(bytes: &[u8], pos: &mut usize, count: usize) -> u64 {
        let value = bytes[*pos..*pos + count]
            .iter()
            .fold(0_u64, |acc, byte| (acc << 8) | u64::from(*byte));
        *pos += count;
        value
    }
    fn build<H: HeapAlloc>(bytes: &[u8], pos: &mut usize, dst: &mut H) -> Result<Term, EtsError> {
        let tag = bytes[*pos];
        *pos += 1;
        Ok(match tag {
            97 => Term::small(be(bytes, pos, 1) as i64).ok_or(EtsError::BadArg)?,
            98 => {
                let value = be(bytes, pos, 4) as u32 as i32;
                TermBuilder::new(dst).int_from_i64(i64::from(value))
            }
            70 => {
                let bits = be(bytes, pos, 8);
                TermBuilder::new(dst).float(f64::from_bits(bits))
            }
            b'I' => Term::atom(Atom(be(bytes, pos, 2) as u32)),
            b'K' => Term::atom(Atom(be(bytes, pos, 3) as u32)),
            106 => Term::NIL,
            104 | 105 => {
                let arity = be(bytes, pos, if tag == 104 { 1 } else { 4 }) as usize;
                let mut elements: smallvec::SmallVec<[Term; 16]> = smallvec::SmallVec::new();
                for _ in 0..arity {
                    elements.push(build(bytes, pos, dst)?);
                }
                TermBuilder::new(dst).tuple(&elements)?
            }
            107 => {
                let len = be(bytes, pos, 2) as usize;
                let chars = &bytes[*pos..*pos + len];
                *pos += len;
                TermBuilder::new(dst).list_from_iter(
                    chars
                        .iter()
                        .map(|&byte| Term::small(i64::from(byte)).unwrap()),
                )?
            }
            108 => {
                let count = be(bytes, pos, 4) as usize;
                let mut elements: smallvec::SmallVec<[Term; 16]> = smallvec::SmallVec::new();
                for _ in 0..count {
                    elements.push(build(bytes, pos, dst)?);
                }
                let mut list = build(bytes, pos, dst)?;
                let mut builder = TermBuilder::new(dst);
                for element in elements.into_iter().rev() {
                    list = builder.cons(element, list);
                }
                list
            }
            109 => {
                let len = be(bytes, pos, 4) as usize;
                let data = &bytes[*pos..*pos + len];
                *pos += len;
                TermBuilder::new(dst).binary(data)?
            }
            88 => {
                *pos += 1;
                let id = be(bytes, pos, 4) as u32;
                let serial = be(bytes, pos, 4) as u32;
                *pos += 4;
                Term::pid(id, serial).ok_or(EtsError::BadArg)?
            }
            _ => {
                // 90: local reference with three words.
                *pos += 2 + 1 + 4;
                let ids = [
                    be(bytes, pos, 4) as u32,
                    be(bytes, pos, 4) as u32,
                    be(bytes, pos, 4) as u32,
                ];
                TermBuilder::new(dst).local_ref(ids)
            }
        })
    }
    let mut pos = 0;
    build(bytes, &mut pos, dst)
}

// Port of erts/emulator/beam/external.c and :810, OTP-29.1.1. The ETS
// external format replaces atom names with local atom-table references.
fn ets_external_atoms(bytes: &[u8], compress: bool) -> Result<Vec<u8>, EtsError> {
    fn take<'a>(bytes: &'a [u8], pos: &mut usize, count: usize) -> Result<&'a [u8], EtsError> {
        let end = pos.checked_add(count).ok_or(EtsError::BadArg)?;
        let value = bytes.get(*pos..end).ok_or(EtsError::BadArg)?;
        *pos = end;
        Ok(value)
    }
    fn number(bytes: &[u8], pos: &mut usize, count: usize) -> Result<usize, EtsError> {
        let mut value = 0_usize;
        for byte in take(bytes, pos, count)? {
            value = value
                .checked_mul(256)
                .and_then(|n| n.checked_add(usize::from(*byte)))
                .ok_or(EtsError::BadArg)?;
        }
        Ok(value)
    }
    fn atom(bytes: &[u8], pos: &mut usize, out: &mut Vec<u8>, tag: u8) -> Result<(), EtsError> {
        let len = if tag == 115 || tag == 119 {
            number(bytes, pos, 1)?
        } else {
            number(bytes, pos, 2)?
        };
        let name = take(bytes, pos, len)?;
        let text = std::str::from_utf8(name).map_err(|_| EtsError::BadArg)?;
        let id = global_atoms().intern(text).map_err(|_| EtsError::BadArg)?.0;
        if id < (1 << 16) {
            out.push(b'I');
            out.extend_from_slice(&(id as u16).to_be_bytes());
        } else if id < (1 << 24) {
            out.push(b'K');
            out.extend_from_slice(&id.to_be_bytes()[1..]);
        } else {
            return Err(EtsError::BadArg);
        }
        Ok(())
    }
    fn local_atom_end(bytes: &[u8], pos: usize) -> Option<usize> {
        let tag = *bytes.get(pos)?;
        let len_pos = pos + 1;
        let (len, data_pos) = if tag == 115 || tag == 119 {
            (usize::from(*bytes.get(len_pos)?), len_pos + 1)
        } else if tag == 100 || tag == 118 {
            (
                usize::from(u16::from_be_bytes(
                    bytes.get(len_pos..len_pos + 2)?.try_into().ok()?,
                )),
                len_pos + 2,
            )
        } else {
            return None;
        };
        (bytes.get(data_pos..data_pos + len)? == b"nonode@nohost").then_some(data_pos + len)
    }
    fn emit_local_atom(out: &mut Vec<u8>) {
        out.push(118);
        out.extend_from_slice(&13_u16.to_be_bytes());
        out.extend_from_slice(b"nonode@nohost");
    }
    fn walk(
        bytes: &[u8],
        pos: &mut usize,
        out: &mut Vec<u8>,
        compress: bool,
    ) -> Result<(), EtsError> {
        let tag = *take(bytes, pos, 1)?.first().unwrap();
        if compress && matches!(tag, 100 | 115 | 118 | 119) {
            return atom(bytes, pos, out, tag);
        }
        if !compress && matches!(tag, b'I' | b'K') {
            let id = number(bytes, pos, if tag == b'I' { 2 } else { 3 })? as u32;
            let name = global_atoms().text(Atom(id)).ok_or(EtsError::BadArg)?;
            out.push(118);
            out.extend_from_slice(&(name.len() as u16).to_be_bytes());
            out.extend_from_slice(name.as_bytes());
            return Ok(());
        }
        out.push(tag);
        match tag {
            97 => out.extend_from_slice(take(bytes, pos, 1)?),
            98 => out.extend_from_slice(take(bytes, pos, 4)?),
            70 => out.extend_from_slice(take(bytes, pos, 8)?),
            99 => out.extend_from_slice(take(bytes, pos, 31)?),
            100 | 115 | 118 | 119 => {
                let count = if tag == 115 || tag == 119 { 1 } else { 2 };
                let len_bytes = take(bytes, pos, count)?;
                out.extend_from_slice(len_bytes);
                let len = len_bytes
                    .iter()
                    .fold(0_usize, |a, b| a * 256 + usize::from(*b));
                out.extend_from_slice(take(bytes, pos, len)?);
            }
            104 => {
                let count = number(bytes, pos, 1)?;
                out.push(count as u8);
                for _ in 0..count {
                    walk(bytes, pos, out, compress)?;
                }
            }
            105 | 116 => {
                let count = number(bytes, pos, 4)?;
                let raw = &bytes[*pos - 4..*pos];
                out.extend_from_slice(raw);
                for _ in 0..count * (if tag == 116 { 2 } else { 1 }) {
                    walk(bytes, pos, out, compress)?;
                }
            }
            106 => {}
            107 => {
                let len = number(bytes, pos, 2)?;
                out.extend_from_slice(&bytes[*pos - 2..*pos]);
                out.extend_from_slice(take(bytes, pos, len)?);
            }
            108 => {
                let count = number(bytes, pos, 4)?;
                out.extend_from_slice(&bytes[*pos - 4..*pos]);
                for _ in 0..count {
                    walk(bytes, pos, out, compress)?;
                }
                walk(bytes, pos, out, compress)?;
            }
            109 => {
                let len = number(bytes, pos, 4)?;
                out.extend_from_slice(&bytes[*pos - 4..*pos]);
                out.extend_from_slice(take(bytes, pos, len)?);
            }
            110 => {
                let len = number(bytes, pos, 1)?;
                out.push(len as u8);
                out.extend_from_slice(take(bytes, pos, len + 1)?);
            }
            111 => {
                let len = number(bytes, pos, 4)?;
                out.extend_from_slice(&bytes[*pos - 4..*pos]);
                out.extend_from_slice(take(bytes, pos, len + 1)?);
            }
            77 => {
                let len = number(bytes, pos, 4)?;
                out.extend_from_slice(&bytes[*pos - 4..*pos]);
                out.extend_from_slice(take(bytes, pos, len + 1)?);
            }
            88 => {
                if compress && let Some(end) = local_atom_end(bytes, *pos) {
                    *pos = end;
                    out.push(106);
                    out.extend_from_slice(take(bytes, pos, 8)?);
                    take(bytes, pos, 4)?;
                    out.extend_from_slice(&[0; 4]);
                } else if !compress && bytes.get(*pos) == Some(&106) {
                    *pos += 1;
                    emit_local_atom(out);
                    out.extend_from_slice(take(bytes, pos, 12)?);
                } else {
                    walk(bytes, pos, out, compress)?;
                    out.extend_from_slice(take(bytes, pos, 12)?);
                }
            }
            120 => {
                if compress && let Some(end) = local_atom_end(bytes, *pos) {
                    *pos = end;
                    out.push(106);
                    out.extend_from_slice(take(bytes, pos, 8)?);
                    take(bytes, pos, 4)?;
                    out.extend_from_slice(&[0; 4]);
                } else if !compress && bytes.get(*pos) == Some(&106) {
                    *pos += 1;
                    emit_local_atom(out);
                    out.extend_from_slice(take(bytes, pos, 12)?);
                } else {
                    walk(bytes, pos, out, compress)?;
                    out.extend_from_slice(take(bytes, pos, 12)?);
                }
            }
            90 => {
                let n = number(bytes, pos, 2)?;
                let raw_count = &bytes[*pos - 2..*pos];
                out.extend_from_slice(raw_count);
                if compress && let Some(end) = local_atom_end(bytes, *pos) {
                    *pos = end;
                    out.push(106);
                    take(bytes, pos, 4)?;
                    out.extend_from_slice(&[0; 4]);
                    out.extend_from_slice(take(bytes, pos, 4 * n)?);
                } else if !compress && bytes.get(*pos) == Some(&106) {
                    *pos += 1;
                    emit_local_atom(out);
                    out.extend_from_slice(take(bytes, pos, 4 + 4 * n)?);
                } else {
                    walk(bytes, pos, out, compress)?;
                    out.extend_from_slice(take(bytes, pos, 4 + 4 * n)?);
                }
            }
            113 => {
                for _ in 0..2 {
                    walk(bytes, pos, out, compress)?;
                }
                walk(bytes, pos, out, compress)?;
            }
            112 => {
                let size = number(bytes, pos, 4)?;
                let size_pos = out.len();
                out.extend_from_slice(&[0; 4]);
                let start = *pos;
                out.extend_from_slice(take(bytes, pos, 1 + 16 + 4 + 4)?);
                walk(bytes, pos, out, compress)?;
                walk(bytes, pos, out, compress)?;
                walk(bytes, pos, out, compress)?;
                let free_count = u32::from_be_bytes(
                    bytes[start + 21..start + 25]
                        .try_into()
                        .map_err(|_| EtsError::BadArg)?,
                ) as usize;
                // NEW_FUN_EXT carries the creator PID before its free variables.
                walk(bytes, pos, out, compress)?;
                for _ in 0..free_count {
                    walk(bytes, pos, out, compress)?;
                }
                // Port of erts/emulator/beam/external.c, OTP-29.1.1.
                // NEW_FUN_EXT's size includes its own four-byte size field.
                if *pos - start + 4 != size {
                    return Err(EtsError::BadArg);
                }
                let new = (out.len() - size_pos) as u32;
                out[size_pos..size_pos + 4].copy_from_slice(&new.to_be_bytes());
            }
            67 => {
                let n = number(bytes, pos, 4)?;
                out.extend_from_slice(&bytes[*pos - 4..*pos]);
                out.extend_from_slice(take(bytes, pos, 1)?);
                for _ in 0..(n + 2) {
                    walk(bytes, pos, out, compress)?;
                }
                for _ in 0..n {
                    walk(bytes, pos, out, compress)?;
                }
            }
            121 => {
                let len = number(bytes, pos, 4)?;
                out.extend_from_slice(&bytes[*pos - 4..*pos]);
                out.extend_from_slice(take(bytes, pos, len)?);
            }
            _ => return Err(EtsError::BadArg),
        }
        Ok(())
    }
    let mut pos = 1;
    if bytes.first() != Some(&131) {
        return Err(EtsError::BadArg);
    }
    let mut out = vec![131];
    walk(bytes, &mut pos, &mut out, compress)?;
    if pos != bytes.len() {
        return Err(EtsError::BadArg);
    }
    Ok(out)
}

pub(crate) struct Compressed {
    pub(crate) elements: Vec<Option<Vec<u8>>>,
    pub(crate) magic_refs: Vec<Option<MagicBin>>,
}

#[derive(Default)]
pub(crate) struct OffHeap {
    // Per-object DbTerm.first_oh; dropping its tokens ports db_free_term cleanup.
    pub(crate) first_oh: usize,
    pub(crate) binary_refs: Vec<arinsal_term::OwnedBinaryRef>,
    pub(crate) nodes: Vec<TermNode>,
    pub(crate) magic: Vec<MagicBin>,
}

impl StoredTerm {
    fn copy(term: Term) -> Result<PlainDbTerm, EtsError> {
        Self::copy_heap(term)
    }

    fn copy_for_table<P: Prefix>(
        term: Term,
        compressed: bool,
        keypos: usize,
        prefix_words: usize,
    ) -> Result<DbTerm<P>, EtsError> {
        // Port of erts/emulator/beam/erl_db_util.c (db_store_term), OTP-29.1.1:
        // even immediate two-element objects have a table-owned tuple in their DbTerm.
        Self::copy_heap_for_table(term, compressed, keypos, prefix_words)
    }

    fn copy_heap_for_table<P: Prefix>(
        term: Term,
        compressed: bool,
        keypos: usize,
        prefix_words: usize,
    ) -> Result<DbTerm<P>, EtsError> {
        let mut fresh = None;
        Self::store_term(None, &mut fresh, term, compressed, keypos, prefix_words)?;
        Ok(fresh.expect("a new DbTerm was built"))
    }

    /// Replace a row from an independent caller term, reusing its DbTerm allocation.
    // Port of erts/emulator/beam/erl_db_hash.c (replace_dbterm) and erl_db_util.c
    // (db_store_term and db_store_term_comp), OTP-29.1.1.
    pub(crate) fn replace_from_input<P: Prefix>(
        old: &mut DbTerm<P>,
        term: Term,
        compressed: bool,
        keypos: usize,
        prefix_words: usize,
    ) -> Result<(), EtsError> {
        Self::store_term(Some(old), &mut None, term, compressed, keypos, prefix_words)
    }

    /// Copy each element of a resized uncompressed tuple into a fresh DbTerm.
    // Port of erts/emulator/beam/erl_db_util.c:db_finalize_resize, OTP-29.1.1.
    fn copy_resized_values<P: Prefix>(
        old: &DbTerm<P>,
        values: &[Term],
        prefix_words: usize,
    ) -> Result<DbTerm<P>, EtsError> {
        if values.len() != old.arity() {
            return Err(EtsError::BadArg);
        }
        let original = (0..values.len())
            .map(|index| old.tuple_element(index).ok_or(EtsError::BadArg))
            .collect::<Result<Vec<_>, _>>()?;
        let mut nwords = old.term_size_words();
        for (previous, next) in original.iter().zip(values) {
            if previous.tagged_word() != next.tagged_word() {
                nwords = nwords
                    .checked_sub(arinsal_term::size_object(*previous))
                    .and_then(|words| words.checked_add(arinsal_term::size_object(*next)))
                    .ok_or(EtsError::BadArg)?;
            }
        }

        let mut replacement = dbterm::build_block::<P>(nwords, |heap| {
            let mut copy_error = None;
            let tuple = TermBuilder::new(heap).tuple_from_fn(values.len(), |index, heap| {
                if copy_error.is_some() {
                    return Term::NIL;
                }
                let value = values[index];
                let size = if value.tagged_word() == original[index].tagged_word() {
                    db_element_size(old, &original, index)
                } else {
                    arinsal_term::size_object(value)
                };
                match arinsal_term::copy_ets_element(value, heap, size) {
                    Ok(copy) => copy,
                    Err(error) => {
                        copy_error = Some(error);
                        Term::NIL
                    }
                }
            })?;
            if let Some(error) = copy_error {
                return Err(EtsError::from(error));
            }
            Ok(tuple)
        })?;
        let shallow = arinsal_term::shallow_copyable(replacement.term(), replacement.words());
        replacement.set_uncompressed_meta(prefix_words, nwords, shallow);
        Ok(replacement)
    }

    // Port of erts/emulator/beam/erl_db_util.c (db_store_term and db_store_term_comp),
    // OTP-29.1.1: the term is sized, one block holds the DbTerm header and the words, and the
    // term is copied into the block (the old one when given).
    fn store_term<P: Prefix>(
        old: Option<&mut DbTerm<P>>,
        fresh: &mut Option<DbTerm<P>>,
        term: Term,
        compressed: bool,
        keypos: usize,
        prefix_words: usize,
    ) -> Result<(), EtsError> {
        fn store<'a, P: Prefix>(
            old: Option<&'a mut DbTerm<P>>,
            fresh: &'a mut Option<DbTerm<P>>,
            nwords: usize,
            fill: impl FnOnce(&mut dbterm::BlockHeap) -> Result<Term, EtsError>,
        ) -> Result<&'a mut DbTerm<P>, EtsError> {
            match old {
                Some(old) => {
                    dbterm::rebuild_block(old, nwords, fill)?;
                    Ok(old)
                }
                None => Ok(fresh.insert(dbterm::build_block(nwords, fill)?)),
            }
        }
        let object = term;
        if !compressed {
            // Port of erts/emulator/beam/erl_db_util.c (db_store_term, a tuple of immediates):
            // the block is exactly the tuple, so it is neither sized nor scanned.
            // SAFETY: the caller holds the source heap live for this call.
            let flat = unsafe { term.tuple_ref() }
                .filter(|tuple| !tuple.is_empty() && tuple.iter().all(|e| !e.is_pointer()))
                .map(|tuple| tuple.len() + 1);
            if let Some(size) = flat {
                let block = store(old, fresh, size, |heap| {
                    arinsal_term::copy_flat_tuple(term, heap)
                        .ok_or(EtsError::from(TermError::BadArg))
                })?;
                block.set_uncompressed_meta(prefix_words, size, true);
                return Ok(());
            }
            // The object is sized once; the same size serves the accounting and the copy.
            let size = arinsal_term::size_object(term);
            let block = store(old, fresh, size, |heap| {
                arinsal_term::copy_struct(term, heap, size).map_err(EtsError::from)
            })?;
            let shallow = arinsal_term::shallow_copyable(block.term(), block.words());
            block.set_uncompressed_meta(prefix_words, size, shallow);
            return Ok(());
        }
        // Port of erts/emulator/beam/erl_db_util.c (copy_to_comp), OTP-29.1.1. Everything that
        // can fail is done before the old block is touched.
        let tuple = term_sequence(term).ok_or(EtsError::BadArg)?;
        let mut compressed_elements = Vec::with_capacity(tuple.len());
        let mut compressed_magic_refs = Vec::with_capacity(tuple.len());
        let mut compressed_magic_copies = Vec::with_capacity(tuple.len());
        let mut compressed_bytes = 0;
        // The block holds the stored tuple and the copies of the uncompressed elements; a
        // magic reference is copied once more for the owner link.
        let mut nwords = 1 + tuple.len();
        for (index, &element) in tuple.iter().enumerate() {
            if index != keypos - 1 && element.is_pointer() {
                if element.classify() == TermKind::Bitstring
                    && let Some(owner) = binary_owner(element)
                {
                    // Port of erts/emulator/beam/external.c (erts_encode_ext_ets), OTP-29.1.1:
                    // ETS compression stores an internal BinRef for a refc binary. The byte
                    // area holds the tag and the BinRef, plus an ErlSubBits when the term is
                    // a view that does not cover the whole binary.
                    let owned = arinsal_term::to_owned(element)?;
                    let whole_binary = match &owned {
                        arinsal_etf::OwnedTerm::Binary(bytes) => {
                            let owner_bytes = owner.capacity().unwrap_or(0);
                            bytes.len() == owner_bytes
                        }
                        _ => false,
                    };
                    compressed_bytes +=
                        1 + std::mem::size_of::<usize>() * (3 + if whole_binary { 0 } else { 5 });
                    nwords += arinsal_term::size_object(element);
                    compressed_elements.push(None);
                    compressed_magic_refs.push(None);
                    compressed_magic_copies.push(false);
                } else {
                    // Keep the expanded size in DbTerm.size for db_alloc_tmp_uncompressed.
                    nwords += arinsal_term::size_object(element);
                    let magic = element.is_magic_ref();
                    if magic {
                        // Compressed bytes carry the reference identity, while ETS retains
                        // its magic owner until the stored row is deleted.
                        compressed_magic_refs.push(element.magic_owner());
                    } else {
                        compressed_magic_refs.push(None);
                    }
                    let owned = arinsal_term::to_owned(element)?;
                    let ext = arinsal_etf::encode(&owned, arinsal_etf::EncodeOptions::default());
                    let mut ext = ets_external_atoms(&ext, true)?;
                    ext.remove(0);
                    compressed_bytes += ext.len();
                    compressed_elements.push(Some(ext));
                    compressed_magic_copies.push(magic);
                }
            } else {
                nwords += arinsal_term::size_object(element);
                compressed_elements.push(None);
                compressed_magic_refs.push(None);
                compressed_magic_copies.push(false);
            }
        }
        let block = store(old, fresh, nwords, |heap| {
            // copy_to_comp leaves tpl at the start of the record and copies the key
            // after it. The update methods can then write tpl[position] in place.
            let mut stored = TermBuilder::new(heap).reserve_tuple_block(tuple.len())?;
            let key = copy_term(tuple[keypos - 1], heap)?;
            for (index, &element) in tuple.iter().enumerate() {
                let value = if index + 1 == keypos {
                    key
                } else if compressed_elements[index].is_some() {
                    if compressed_magic_copies[index] {
                        copy_term(element, heap)?;
                    }
                    Term::NIL
                } else {
                    copy_term(element, heap)?
                };
                stored.write_term(value)?;
            }
            Ok(stored.finish()?)
        })?;
        // A compressed object stores a placeholder tuple; its copy size is that of the stored
        // term, not of the uncompressed source.
        let term_size_words = arinsal_term::size_object(block.term());
        let shallow = nwords == term_size_words
            && arinsal_term::shallow_copyable(block.term(), block.words());
        let db_size_words =
            Self::accounted_words(object, keypos, true, prefix_words, compressed_bytes);
        block.set_compressed_meta(
            term_size_words,
            nwords,
            db_size_words,
            shallow,
            Compressed {
                elements: compressed_elements,
                magic_refs: compressed_magic_refs,
            },
        );
        Ok(())
    }

    fn copy_heap<P: Prefix>(term: Term) -> Result<DbTerm<P>, EtsError> {
        Self::copy_heap_for_table(term, false, 1, 1)
    }

    pub(crate) fn exact_eq_input(&self, other: Term) -> bool {
        self.exact_eq_term(other)
    }

    fn raw_term(&self) -> Option<Term> {
        if self.compressed_elements().iter().any(Option::is_some) {
            None
        } else {
            Some(self.term())
        }
    }

    fn arity(&self) -> usize {
        arinsal_term::erl_term::tuple_arity(self.term()).unwrap_or(0)
    }

    pub(crate) fn compressed_elements(&self) -> &[Option<Vec<u8>>] {
        self.compressed().map_or(&[], |c| &c.elements)
    }

    fn compressed_magic_refs(&self) -> &[Option<MagicBin>] {
        self.compressed().map_or(&[], |c| &c.magic_refs)
    }

    /// Overwrite the immediate element at zero-based `index` with another immediate, as
    /// erts writes a counter into the stored tuple when its size does not change.
    ///
    /// Port of erts/emulator/beam/erl_db_util.c (db_do_update_element, the immediate
    /// case), OTP-29.1.1.
    fn set_immediate_element(&mut self, index: usize, value: Term) -> bool {
        if value.is_pointer() || self.tuple_element(index).is_none_or(Term::is_pointer) {
            return false;
        }
        let term = self.term();
        if !self.compressed_elements().is_empty() || !term.is_pointer() {
            return false;
        }
        let words = self.words_mut();
        // The tuple heads this object's own block, so element `index` is word `index + 1`.
        if term.tagged_word() & !7 != words.as_ptr() as u64 || index + 1 >= words.len() {
            return false;
        }
        words[index + 1] = value.tagged_word();
        true
    }

    /// Replace an equal-sized boxed counter in its existing DbTerm words.
    // Port of erts/emulator/beam/erl_db_util.c (db_do_update_element's self-contained case),
    // OTP-29.1.1: erts memcpys the new bignum over the old one; the value is written there
    // directly.
    fn overwrite_boxed_element(&mut self, index: usize, value: Term) -> bool {
        if !self.compressed_elements().is_empty() {
            return false;
        }
        let Some(old) = self.tuple_element(index) else {
            return false;
        };
        if !old.is_pointer() {
            return false;
        }
        let old_words = arinsal_term::size_object(old);
        let address = (old.tagged_word() & !7) as usize;
        let words = self.words_mut();
        let base = words.as_ptr() as usize;
        let Some(offset) = address
            .checked_sub(base)
            .filter(|offset| offset % 8 == 0)
            .map(|offset| offset / 8)
        else {
            return false;
        };
        let Some(destination) = words.get_mut(offset..offset + old_words) else {
            return false;
        };
        let mut slot = dbterm::BlockHeap::over(destination);
        arinsal_term::raw::with_bignum_digits(value, |digits, negative| {
            match TermBuilder::new(&mut slot).int_from_digits(digits, negative) {
                Ok(term) => term.is_pointer() && slot.used_words() == old_words,
                Err(_) => false,
            }
        })
        .expect("counter replacement is a bignum")
    }

    fn tuple_element(&self, index: usize) -> Option<Term> {
        // SAFETY: this object retains the heap containing its tuple.
        unsafe { self.term().tuple_ref() }.and_then(|tuple| tuple.get(index))
    }

    pub(crate) fn copy_element_out<H: HeapAlloc>(
        &self,
        index: usize,
        dst: &mut H,
    ) -> Result<Term, EtsError> {
        if let Some(bytes) = self
            .compressed_elements()
            .get(index)
            .and_then(Option::as_ref)
        {
            if let Some(owner) = self
                .compressed_magic_refs()
                .get(index)
                .and_then(Option::as_ref)
            {
                return Ok(TermBuilder::new(dst).magic_ref(owner.clone()));
            }
            let mut ext = Vec::with_capacity(bytes.len() + 1);
            ext.push(131);
            ext.extend_from_slice(bytes);
            let ext = ets_external_atoms(&ext, false)?;
            let owned = arinsal_etf::decode(&ext).map_err(|_| EtsError::BadArg)?;
            return Ok(arinsal_term::from_owned(&owned, dst)?);
        }
        Ok(copy_term(
            self.tuple_element(index).ok_or(EtsError::BadArg)?,
            dst,
        )?)
    }

    fn exact_eq_term(&self, other: Term) -> bool {
        // SAFETY: `self` owns the tuple heap for the duration of this comparison.
        let Some(left) = term_sequence(self.term()) else {
            return false;
        };
        let Some(right) = term_sequence(other) else {
            return false;
        };
        left.len() == right.len()
            && left
                .iter()
                .zip(right.iter())
                .enumerate()
                .all(|(index, (stored, value))| {
                    if self
                        .compressed_elements()
                        .get(index)
                        .and_then(Option::as_ref)
                        .is_some()
                    {
                        arinsal_term::to_owned(*value)
                            .ok()
                            .map(|value| {
                                let encoded = arinsal_etf::encode(
                                    &value,
                                    arinsal_etf::EncodeOptions::default(),
                                );
                                let Ok(mut bytes) = ets_external_atoms(&encoded, true) else {
                                    return false;
                                };
                                bytes.remove(0);
                                self.compressed_elements()[index].as_ref() == Some(&bytes)
                            })
                            .unwrap_or(false)
                    } else {
                        exact_eq(*stored, *value)
                    }
                })
    }

    fn exact_eq_stored(&self, other: &StoredTerm) -> bool {
        if self.compressed_elements().iter().any(Option::is_some)
            || other.compressed_elements().iter().any(Option::is_some)
        {
            return self.compressed_elements() == other.compressed_elements()
                && self.copy_equal_uncompressed(other);
        }
        exact_eq(self.term(), other.term())
    }

    fn copy_equal_uncompressed(&self, other: &StoredTerm) -> bool {
        // SAFETY: each StoredTerm owns the heap containing its tuple.
        let Some(left) = term_sequence(self.term()) else {
            return false;
        };
        let Some(right) = term_sequence(other.term()) else {
            return false;
        };
        left.len() == right.len()
            && left
                .iter()
                .zip(right.iter())
                .enumerate()
                .all(|(i, (a, b))| {
                    if self
                        .compressed_elements()
                        .get(i)
                        .and_then(Option::as_ref)
                        .is_some()
                    {
                        self.compressed_elements()[i]
                            == other.compressed_elements().get(i).cloned().unwrap_or(None)
                    } else {
                        exact_eq(*a, *b)
                    }
                })
    }

    fn copy_out<H: HeapAlloc>(&self, dst: &mut H) -> Result<Term, EtsError> {
        if !self.compressed_elements().iter().any(Option::is_some) {
            return self.copy_uncompressed(self.term(), dst);
        }
        // SAFETY: this object owns the heap containing its tuple.
        let tuple = term_sequence(self.term()).ok_or(EtsError::BadArg)?;
        let mut elements = Vec::with_capacity(tuple.len());
        for (index, element) in tuple.into_iter().enumerate() {
            elements.push(self.copy_compressed_element(index, element, dst)?);
        }
        Ok(TermBuilder::new(dst).tuple(&elements)?)
    }

    fn copy_compressed_element<H: HeapAlloc>(
        &self,
        index: usize,
        element: Term,
        dst: &mut H,
    ) -> Result<Term, EtsError> {
        if let Some(bytes) = self
            .compressed_elements()
            .get(index)
            .and_then(Option::as_ref)
        {
            if let Some(owner) = self
                .compressed_magic_refs()
                .get(index)
                .and_then(Option::as_ref)
            {
                return Ok(TermBuilder::new(dst).magic_ref(owner.clone()));
            }
            if ets_fast_supported(bytes) {
                return decode_ets_fast(bytes, dst);
            }
            let mut ext = Vec::with_capacity(bytes.len() + 1);
            ext.push(131);
            ext.extend_from_slice(bytes);
            let ext = ets_external_atoms(&ext, false)?;
            let owned = arinsal_etf::decode(&ext).map_err(|_| EtsError::BadArg)?;
            return Ok(arinsal_term::from_owned(&owned, dst)?);
        }
        Ok(copy_term(element, dst)?)
    }

    /// Copy a lookup row with the key-first element order used by `db_copy_from_comp`.
    // Port of erts/emulator/beam/erl_db_util.c (`db_copy_from_comp`), OTP-29.1.1.
    fn copy_out_for_lookup<H: HeapAlloc>(
        &self,
        keypos: usize,
        dst: &mut H,
    ) -> Result<Term, EtsError> {
        if self.compressed().is_some() {
            let tuple = term_sequence(self.term()).ok_or(EtsError::BadArg)?;
            return TermBuilder::new(dst).tuple_from_fn_key_first(
                tuple.len(),
                keypos,
                |index, dst| self.copy_compressed_element(index, tuple[index], dst),
            );
        }
        self.copy_uncompressed(self.term(), dst)
    }

    // Port of erts/emulator/beam/erl_db_util.h (db_copy_object_from_ets), OTP-29.1.1.
    #[inline]
    fn copy_uncompressed<H: HeapAlloc>(&self, term: Term, dst: &mut H) -> Result<Term, EtsError> {
        if self.shallow() {
            return Ok(arinsal_term::copy_shallow(term, self.words(), dst)?);
        }
        Ok(arinsal_term::copy_struct(
            term,
            dst,
            self.term_size_words(),
        )?)
    }

    /// Copy one compressed ETS object directly into its contiguous temporary `DbTerm` words.
    // Port of `db_copy_from_comp` in erts/emulator/beam/erl_db_util.c, OTP-29.1.1: reserve the
    // tuple first, then copy or decode each element into the same temporary allocation.
    fn copy_out_temporary(
        &self,
        keypos: usize,
        dst: &mut arinsal_term::TemporaryHeap,
    ) -> Result<Term, EtsError> {
        let tuple = term_sequence(self.term()).ok_or(EtsError::BadArg)?;
        dst.tuple_from_fn(tuple.len(), keypos, |index, dst| {
            self.copy_compressed_element(index, tuple[index], dst)
        })
    }

    /// Copy this DbTerm and its result-list cell from one `HAlloc` reservation.
    // Port of erts/emulator/beam/erl_db_hash.c (`build_term_list`) and
    // erl_db_util.h (`db_copy_object_from_ets`), OTP-29.1.1.
    fn copy_cons<H: HeapAlloc>(&self, keypos: usize, dst: &mut H) -> Result<Term, EtsError> {
        let mut heap = HeapReservation::new(dst, self.alloc_words() + 2);
        let copied = self.copy_out_for_lookup(keypos, &mut heap)?;
        Ok(TermBuilder::new(&mut heap).cons(copied, Term::NIL))
    }

    fn accounted_words(
        term: Term,
        keypos: usize,
        compressed: bool,
        prefix_words: usize,
        compressed_bytes: usize,
    ) -> usize {
        if !compressed {
            return prefix_words + 2 + arinsal_term::size_object(term);
        }
        // SAFETY: callers validate the object tuple and retain its source heap.
        let tuple = term_sequence(term).expect("ETS object is a tuple");
        let key_words =
            arinsal_term::size_object(*tuple.get(keypos - 1).expect("validated key position"));
        let bytes = (prefix_words + 2 + tuple.len() + 2) * 8 + key_words * 8 + compressed_bytes;
        bytes.div_ceil(8)
    }

    pub(crate) fn refc_binaries<H: HeapAlloc>(&self, dst: &mut H) -> Result<Vec<Term>, EtsError> {
        // Port of erts/emulator/beam/erl_bif_info.c (`erts_bld_bin_list`),
        // OTP-29.1.1: report each BinRef from this DbTerm's first_oh chain.
        let Some(off_heap) = self.off_heap() else {
            return Ok(Vec::new());
        };
        let mut terms = Vec::with_capacity(off_heap.binary_refs.len());
        for binary in off_heap.binary_refs.iter().rev() {
            let mut builder = TermBuilder::new(dst);
            let address = builder.int_from_i128(binary.header_ptr() as usize as i128);
            let size = builder.int_from_i128(binary.capacity().ok_or(EtsError::BadArg)? as i128);
            let refc = builder.int_from_i128(binary.ref_count().ok_or(EtsError::BadArg)? as i128);
            terms.push(builder.tuple(&[address, size, refc])?);
        }
        Ok(terms)
    }

    fn term_for_match<H: HeapAlloc>(&self, scratch: &mut H) -> Result<Term, EtsError> {
        self.copy_out(scratch)
    }

    fn term_for_filter<H: HeapAlloc>(&self, scratch: &mut H) -> Result<Term, EtsError> {
        if !self.compressed_elements().iter().any(Option::is_some) {
            return Ok(self.term());
        }
        self.term_for_match(scratch)
    }

    /// Run a match operation while a compressed row's decoded tuple is resident in `temp_alloc`.
    // Port of `db_alloc_tmp_uncompressed` / `db_free_tmp_uncompressed` in erl_db_util.c,
    // OTP-29.1.1: keep the independent temporary tuple and its off-heap chain alive through
    // matching, then release both before advancing to the next row.
    fn with_term_for_filter<R>(
        &self,
        keypos: usize,
        run: impl FnOnce(Term, Option<&StoredTerm>) -> Result<R, EtsError>,
    ) -> Result<R, EtsError> {
        if self.compressed().is_none() {
            return run(self.term(), Some(self));
        }
        let mut temporary = arinsal_term::TemporaryHeap::new(self.alloc_words())
            .map_err(|_| EtsError::Term(TermError::SystemLimit))?;
        let term = self.copy_out_temporary(keypos, &mut temporary)?;
        run(term, None)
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
        .ok_or(EtsError::BadArgCause("default"))?;
    tuple.with_element_on_heap(heap, keypos - 1, key, copy_to_table)
}

/// The mutable tuple elements for `DB_MUST_RESIZE`, with decoded terms retained until finalize.
type DbUpdateTuple = (VecHeap, Vec<Term>);

// Port of erts/emulator/beam/erl_db_util.c (db_alloc_tmp_uncompressed), OTP-29.1.1.
#[cold]
fn db_update_tuple(object: &StoredTerm) -> Result<DbUpdateTuple, EtsError> {
    let mut scratch = VecHeap::new();
    let tuple = object.term_for_filter(&mut scratch)?;
    let fields = term_sequence(tuple).expect("stored record is a tuple");
    Ok((scratch, fields))
}

// Port of erts/emulator/beam/erl_db_util.c (db_finalize_resize), OTP-29.1.1.
#[cold]
fn db_finalize_resize<P: Prefix>(
    object: &mut DbTerm<P>,
    options: &TableOptions,
    (mut scratch, fields): DbUpdateTuple,
) -> Result<DbTerm<P>, EtsError> {
    let prefix_words = std::mem::offset_of!(dbterm::Node<P>, data) / 8;
    let replacement = if options.compressed {
        let tuple = TermBuilder::new(&mut scratch).tuple(&fields)?;
        StoredTerm::copy_for_table(tuple, true, options.keypos, prefix_words)?
    } else {
        StoredTerm::copy_resized_values(object, &fields, prefix_words)?
    };
    Ok(object.replace_row(replacement))
}

// Port of erts/emulator/beam/erl_db.c (do_update_element) and erl_db_util.c
// (db_do_update_element), OTP-29.1.1.
fn update_element_record<P: Prefix>(
    (object, expanded): (&mut DbTerm<P>, &mut Option<DbUpdateTuple>),
    updates: &[Option<(usize, Term)>],
    options: TableOptions,
) -> Result<(), EtsError> {
    let arity = object.arity();
    for &update in updates {
        let Some((position, _)) = update else {
            return Err(EtsError::BadArg);
        };
        if position == options.keypos {
            return Err(EtsError::BadArgCause("keypos"));
        }
        if position == 0 || position > arity {
            return Err(EtsError::BadArgCause("position"));
        }
    }
    let in_place = object.compressed_elements().is_empty()
        && updates.iter().flatten().all(|&(position, value)| {
            !value.is_pointer()
                && object
                    .tuple_element(position - 1)
                    .is_some_and(|value| !value.is_pointer())
        });
    if in_place {
        for &(position, value) in updates.iter().flatten() {
            let written = object.set_immediate_element(position - 1, value);
            debug_assert!(written);
        }
        return Ok(());
    }
    let (scratch, mut values) = db_update_tuple(object)?;
    for &(position, value) in updates.iter().flatten() {
        values[position - 1] = value;
    }
    *expanded = Some((scratch, values));
    Ok(())
}

// Port of erts/emulator/beam/erl_db_catree.c (db_lookup_dbterm_catree, db_finalize_dbterm_catree).
fn update_element_catree<H: HeapAlloc>(
    tree: &CATree,
    key: Term,
    updates: &[Option<(usize, Term)>],
    default: Option<Term>,
    options: TableOptions,
    heap: &mut H,
) -> Result<bool, EtsError> {
    let progress = arinsal_thr_progress::erts_thr_progress_unmanaged_delay();
    let mut lock = None;
    let result = match tree.db_lookup_dbterm(&mut lock, (key, default), &options, &progress, heap) {
        Ok(Some(mut handle)) => {
            let result = update_element_record(handle.record(), updates, options);
            handle
                .finalize(result.is_ok(), &options)
                .and(result)
                .map(|()| true)
        }
        Ok(None) => Ok(false),
        Err(error) => Err(error),
    };
    tree.db_finalize_dbterm(lock.expect("the lookup locked its base"), &progress);
    result
}

// Port of erts/emulator/beam/erl_db.c (do_update_counter) and erl_db_catree.c
// (db_lookup_dbterm_catree, db_finalize_dbterm_catree), OTP-29.1.1.
fn update_counter_catree<H: HeapAlloc>(
    tree: &CATree,
    key: Term,
    operations: Term,
    return_list: bool,
    default: Option<Term>,
    options: &TableOptions,
    heap: &mut H,
) -> Result<Term, EtsError> {
    let progress = arinsal_thr_progress::erts_thr_progress_unmanaged_delay();
    let mut lock = None;
    let result = match tree.db_lookup_dbterm(&mut lock, (key, default), options, &progress, heap) {
        Ok(Some(mut handle)) => {
            let result =
                update_counter_record(handle.record(), options, operations, return_list, heap);
            handle.finalize(result.is_ok(), options).and(result)
        }
        Ok(None) => Err(EtsError::BadArgCause("badkey")),
        Err(error) => Err(error),
    };
    tree.db_finalize_dbterm(lock.expect("the lookup locked its base"), &progress);
    result
}

/// Size one uncompressed ETS tuple element from its start to the next top-level element.
// Port of erts/emulator/beam/erl_db_util.c:db_element_size, OTP-29.1.1.
fn db_element_size<P: Prefix>(object: &DbTerm<P>, tuple: &[Term], index: usize) -> usize {
    let element = tuple[index];
    if !element.is_pointer() || element.is_literal() {
        return 0;
    }
    let words = object.words();
    let start = (element.tagged_word() & !7) as usize;
    let end = tuple
        .iter()
        .skip(index + 1)
        .filter(|next| next.is_pointer() && !next.is_literal())
        .map(|next| (next.tagged_word() & !7) as usize)
        .next()
        .unwrap_or_else(|| words.as_ptr() as usize + words.len() * 8);
    debug_assert!(end >= start);
    (end - start) / 8
}

fn global_true() -> Atom {
    global_atoms().intern("true").unwrap()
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

enum Storage {
    Hash(HashStorage),
    Ordered(TreeRoot),
    CATree(CATree),
}

/// An object already copied into table-owned storage, ready for `Table::insert_prepared`.
pub struct PreparedObject {
    stored: StoredObject,
    hash: u64,
}

/// A copied object in the form of the table type it was made for: `HashDbTerm` or `TreeDbTerm`.
pub(crate) enum StoredObject {
    Hash(HashDbTerm),
    Tree(TreeDbTerm),
}

impl StoredObject {
    /// Copy `term` for a table with these options (`new_dbterm`).
    fn make(options: &TableOptions, term: Term) -> Result<Self, EtsError> {
        let prefix_words = if options.table_type == TableType::OrderedSet {
            3
        } else {
            2
        };
        Self::make_with_prefix(options, term, prefix_words)
    }

    fn make_with_prefix(
        options: &TableOptions,
        term: Term,
        prefix_words: usize,
    ) -> Result<Self, EtsError> {
        let (compressed, keypos) = (options.compressed, options.keypos);
        Ok(if options.table_type == TableType::OrderedSet {
            Self::Tree(StoredTerm::copy_for_table(
                term,
                compressed,
                keypos,
                prefix_words,
            )?)
        } else {
            Self::Hash(StoredTerm::copy_for_table(
                term,
                compressed,
                keypos,
                prefix_words,
            )?)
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

/// One ETS table, with table-owned object heaps.
pub struct Table {
    /// The magic reference of this table (`tb->common.btid`).
    btid: raw::TableBtid,
    /// Permission and transition bits in `DbTableCommon.status`, under the table lock.
    status: u32,
    /// Creation options and owner metadata.
    pub options: TableOptions,
    storage: Storage,
    fixed: std::sync::atomic::AtomicUsize,
    /// `DbTableCommon.fixlock` protects the fixation tree and its first-fix timestamps while
    /// callers hold the table read lock, as in `fix_table_locked` and `unfix_table_locked`.
    fixlock: std::sync::Mutex<FixationState>,
    _heir_data: Option<PlainDbTerm>,
    /// The operation other processes must help finish before they may use the table
    /// (erts `DB_BUSY` with `continuation_ctx`, or a trapping `delete_all_objects`).
    busy: Option<BusyOp>,
}

struct FixationState {
    system_time: Option<PlainDbTerm>,
    monotonic_time: Option<PlainDbTerm>,
    fixing_procs: raw::FixingProcs,
}

/// The work a busy table is waiting for helpers to complete.
// Port of erts/emulator/beam/erl_db.c (DB_BUSY in ets_internal_delete_all_2) and
// :2315 (DB_BUSY with the insert_2_list continuation), OTP-29.1.1.
enum BusyOp {
    /// `ets:delete_all_objects/1` released the objects a slice at a time.
    DeleteAll(Garbage),
    /// A list insert whose remaining objects are already copied into table form.
    InsertList(InsertListCtx),
}

/// The remaining objects of a trapping `ets:insert/2` list insert, shared with the process
/// that started it so that it can collect the result whoever finishes the work.
// Port of erts/emulator/beam/erl_db.c (ets_insert_2_list_info), OTP-29.1.1.
pub struct InsertListCtx {
    pending: std::collections::VecDeque<PreparedObject>,
    member_cursor: Option<usize>,
    destroy_copied: bool,
    outcome: Arc<std::sync::atomic::AtomicU8>,
}

/// Result slot of a trapped list insert: 0 not yet known, 1 `true`, 2 `false`.
pub type InsertOutcome = Arc<std::sync::atomic::AtomicU8>;

impl Table {
    fn fixed_count(&self) -> usize {
        self.fixed.load(AtomicOrdering::Acquire)
    }

    fn is_fixed(&self) -> bool {
        self.fixed_count() != 0
    }

    /// The table's reference term: the magic reference whose binary owns the table, as erts'
    /// `make_tid` builds from `tb->common.btid`.
    // Port of erts/emulator/beam/erl_db.c (make_tid), OTP-29.1.1.
    pub fn tid_term<H: HeapAlloc>(&self, dst: &mut H) -> Result<Term, EtsError> {
        let owner = self.btid.retain();
        Ok(TermBuilder::new(dst).magic_ref(owner))
    }

    /// Retain the table's btid while dropping and reacquiring its lock.
    // Port of erts/emulator/beam/erl_db.c (unfix_table_locked), OTP-29.1.1.
    pub fn tid(&self) -> Tid {
        Tid::from_magic(self.btid.retain())
    }

    /// Whether `ets_delete_1` has set `DB_DELETE` for this table.
    // Port of erts/emulator/beam/erl_db.c (`db_get_table_aux`, `handle_lacking_permission`), OTP-29.1.1.
    pub fn is_detached(&self) -> bool {
        self.status & DB_DELETE != 0
    }

    /// Set `DB_DELETE` under the table's write lock before changing ownership or identity.
    // Port of erts/emulator/beam/erl_db.c (ets_delete_1), OTP-29.1.1.
    pub fn mark_deleted(&mut self) {
        self.status = (self.status & !(DB_PROTECTION | DB_BUSY)) | DB_DELETE;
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
        self.status & what != 0
    }

    /// `DbTable.common.the_name` during a live table operation.
    pub fn name(&self) -> Atom {
        SharedTable::from_magic(self.btid.retain()).name()
    }

    // Port of erts/emulator/beam/erl_db.c (`ets_new`, `make_btid`), OTP-29.1.1.
    fn new(
        mut options: TableOptions,
        refn: Option<[u32; 3]>,
    ) -> Result<(Self, MagicBin), EtsError> {
        if options.keypos == 0 {
            return Err(EtsError::BadArg);
        }
        options.normalize_erts_lock_flags()?;
        let storage = if options.table_type == TableType::OrderedSet {
            if options.write_concurrency == WriteConcurrency::Disabled {
                Storage::Ordered(TreeRoot::new())
            } else {
                Storage::CATree(CATree::new(
                    options.keypos,
                    options.read_concurrency,
                    options.decentralized_counters,
                ))
            }
        } else {
            Storage::Hash(HashStorage::new(
                options.write_concurrency,
                options.decentralized_counters,
                options.read_concurrency,
            ))
        };
        let heir_data = options
            .heir
            .map(|heir| StoredTerm::copy_heap(heir.data))
            .transpose()?;
        if let (Some(heir), Some(data)) = (&mut options.heir, &heir_data) {
            heir.data = data.raw_term().unwrap();
        }
        // Port of erts/emulator/beam/erl_db.c (make_btid), OTP-29.1.1.
        let magic = MagicBin::create_magic_indirection(
            TableReference {
                table: raw::TablePointer::new(),
            },
            refn,
        );
        let table = Self {
            btid: raw::TableBtid::new(&magic),
            status: options.protection.status_bits(),
            options,
            storage,
            fixed: std::sync::atomic::AtomicUsize::new(0),
            fixlock: std::sync::Mutex::new(FixationState {
                system_time: None,
                monotonic_time: None,
                fixing_procs: raw::FixingProcs::new(),
            }),
            _heir_data: heir_data,
            busy: None,
        };
        Ok((table, magic))
    }

    /// OTP-compatible object count, including hash counter wrap behavior.
    pub fn len(&self) -> usize {
        match &self.storage {
            Storage::Ordered(root) => root.count(),
            Storage::CATree(tree) => tree.count(),
            // An unsigned view of the signed counter: erts reads it as Uint, so a counter pushed
            // below zero by pseudo-deleted siblings (db_take_hash) wraps.
            Storage::Hash(storage) => storage.counters().read_approx(NITEMS_COUNTER_ID) as usize,
        }
    }

    /// Whether the table has no objects.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Check ordered storage balance factors and cached subtree sizes.
    #[doc(hidden)]
    pub fn avl_invariants_hold(&self) -> bool {
        match &self.storage {
            Storage::Ordered(root) => Node::validate_links(root) == Some(root.count()),
            Storage::CATree(tree) => tree.validate(),
            Storage::Hash(_) => true,
        }
    }

    /// Expose CA-tree adaptation state to the port validation harness.
    #[doc(hidden)]
    pub fn catree_debug_base_count(&self) -> Option<usize> {
        match &self.storage {
            Storage::CATree(tree) => Some(tree.base_count()),
            _ => None,
        }
    }

    /// Set the CA-tree test split mode for one ETS table.
    pub fn debug_force_split(&self, on: bool) -> bool {
        if let Storage::CATree(tree) = &self.storage {
            tree.force_split(on);
            true
        } else {
            false
        }
    }

    /// Set the CA-tree randomized split/join test mode for one ETS table.
    pub fn debug_random_split_join(&self, on: bool) -> bool {
        if let Storage::CATree(tree) = &self.storage {
            tree.debug_random_split_join(on);
            true
        } else {
            false
        }
    }

    /// Drive a lock-stat transition deterministically in the port validation harness.
    #[doc(hidden)]
    pub fn catree_debug_adjust_contention(&self, key: Term, amount: i64) -> bool {
        if let Storage::CATree(tree) = &self.storage {
            tree.adjust_contention(key, amount);
            true
        } else {
            false
        }
    }

    /// Return core table metadata. The VM adds memory and scheduler details.
    pub fn info(&self) -> TableInfo {
        let key_count = match &self.storage {
            Storage::Ordered(root) => root.count(),
            Storage::CATree(tree) => tree.count(),
            Storage::Hash(storage) => storage.key_count(self.options.keypos),
        };
        TableInfo {
            size: self.len(),
            key_count,
            fixed: self.fixed_count(),
            options: self.options,
        }
    }

    /// The table's `common.counters` (`DbTable.common.counters`).
    pub fn counters(&self) -> &flxctr::FlxCtr {
        match &self.storage {
            Storage::Ordered(root) => root.counters(),
            Storage::CATree(tree) => tree.counters(),
            Storage::Hash(storage) => storage.counters(),
        }
    }

    /// Heap and table allocations, reported in machine words.
    pub fn memory_words(&self) -> usize {
        self.memory_words_for_schedulers(1)
    }

    /// Return the OTP table header, segment, and lock words excluding stored row blocks.
    pub fn structure_memory_words_for_schedulers(&self, schedulers: usize) -> usize {
        // Port of erl_db_hash.c and erl_db_tree.c, OTP-29.1.1.
        // OTP's frequent-read rwlocks reserve one cache line per reader group plus
        // two bookkeeping lines. Its decentralized counter array reserves one
        // cache-line counter slot per scheduler plus one spare slot.
        let schedulers = schedulers.max(1);
        let concurrent = schedulers > 1 && self.options.protection != Protection::Private;
        let rwlock_words = 8 * (schedulers + 2);
        match &self.storage {
            Storage::Ordered(_) => {
                (146 - TABLE_HEADER_SHRINK)
                    + usize::from(concurrent && self.options.read_concurrency) * rwlock_words
            }
            Storage::CATree(_) => {
                if concurrent {
                    // Port of erl_db_catree.c and erl_flxctr.c,
                    // OTP-29.1.1. This includes the initial base node, its lock,
                    // and (when enabled) the decentralized counter allocation.
                    (93 - TABLE_HEADER_SHRINK - CATREE_BASE_SHRINK)
                        + 8 * schedulers
                        + if self.options.decentralized_counters {
                            18 + 8 * schedulers
                        } else {
                            0
                        }
                        + usize::from(self.options.read_concurrency) * rwlock_words
                } else {
                    146 - TABLE_HEADER_SHRINK
                }
            }
            Storage::Hash(storage) => {
                // The empty hash table reports 312 words on OTP 29.1.1/M1;
                // its initial segment is included in that allocation total.
                // Port of erl_db_hash.c: an extended segment uses
                // 2048 bucket words. The first extension table has 256
                // pointers; later tables grow by 128 pointers at a time.
                let lock_count = storage.lock_count();
                let fine_locks = if !concurrent || lock_count == 1 {
                    0
                } else {
                    // Port of erl_db_hash.c and erl_db_hash.h:54-69,
                    // OTP-29.1.1. The cache-line padded lock slots and the
                    // runtime-sized reader arrays are included in the ETS counter.
                    16 * lock_count
                        + rwlock_words
                        + if storage.lock_array_is_frequent_read() {
                            lock_count * rwlock_words
                        } else {
                            0
                        }
                };
                let read_lock = if concurrent
                    && self.options.read_concurrency
                    && self.options.write_concurrency == WriteConcurrency::Disabled
                {
                    rwlock_words
                } else {
                    0
                };
                let decentralized = if self.options.decentralized_counters
                    && self.options.write_concurrency != WriteConcurrency::Disabled
                    && concurrent
                {
                    18 + 8 * schedulers
                } else {
                    0
                };
                (312 - TABLE_HEADER_SHRINK)
                    + storage.extended_segment_words()
                    + fine_locks
                    + read_lock
                    + decentralized
            }
        }
    }

    /// Return the OTP table allocation total for the runtime's scheduler count.
    // `sizeof(DbTable)` depends on the platform's pthread mutex size, see
    // `TABLE_HEADER_SHRINK` / `CATREE_BASE_SHRINK`; the constants below are the macOS values.
    pub fn memory_words_for_schedulers(&self, schedulers: usize) -> usize {
        let object_words = match &self.storage {
            Storage::Ordered(root) => root.object_memory_words().max(0) as usize,
            Storage::CATree(tree) => tree.object_memory_words().max(0) as usize,
            Storage::Hash(storage) => storage.object_memory_words().max(0) as usize,
        };
        self.structure_memory_words_for_schedulers(schedulers) + object_words
    }

    /// Return one `ets:info/2` value. `node` comes from the owning VM.
    pub fn info_item<H: HeapAlloc>(
        &self,
        key: &str,
        node: Term,
        dst: &mut H,
    ) -> Result<Term, EtsError> {
        self.info_item_for_schedulers(key, node, dst, 1)
    }

    /// Return one `ets:info/2` value using the owning runtime's scheduler count.
    pub fn info_item_for_schedulers<H: HeapAlloc>(
        &self,
        key: &str,
        node: Term,
        dst: &mut H,
        schedulers: usize,
    ) -> Result<Term, EtsError> {
        self.info_item_with_counters(key, node, dst, schedulers, None)
    }

    /// `table_info` of `erl_db.c`, with `size` and `memory` taken from a counter snapshot
    /// (`ets_info_1/2` read them from `erts_flxctr_snapshot`, not from the table).
    pub fn info_item_with_counters<H: HeapAlloc>(
        &self,
        key: &str,
        node: Term,
        dst: &mut H,
        schedulers: usize,
        counters: Option<CounterValues>,
    ) -> Result<Term, EtsError> {
        let atom = |name: &str| -> Term { Term::atom(global_atoms().intern(name).unwrap()) };
        let bool_term = |value: bool| atom(if value { "true" } else { "false" });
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
            "id" => Ok(self.tid_term(dst)?),
            "name" => Ok(Term::atom(self.name())),
            "type" => Ok(atom(match self.options.table_type {
                TableType::Set => "set",
                TableType::OrderedSet => "ordered_set",
                TableType::Bag => "bag",
                TableType::DuplicateBag => "duplicate_bag",
            })),
            "keypos" => int_term(self.options.keypos, dst),
            "protection" => Ok(atom(match self.options.protection {
                Protection::Private => "private",
                Protection::Protected => "protected",
                Protection::Public => "public",
            })),
            "owner" => Ok(copy_term(self.options.owner, dst)?),
            // Port of erts/emulator/beam/erl_db.c (table_info), OTP-29.1.1.
            "heir" => match self.options.heir {
                Some(heir) => Ok(copy_term(heir.pid, dst)?),
                None => Ok(atom("none")),
            },
            "size" => match counters {
                Some(counters) => int_term(counters.size as usize, dst),
                None => int_term(self.len(), dst),
            },
            "memory" => match counters {
                Some(counters) => int_term(counters.memory_words, dst),
                None => int_term(self.memory_words_for_schedulers(schedulers), dst),
            },
            "node" => Ok(copy_term(node, dst)?),
            "named_table" => Ok(bool_term(self.options.named_table)),
            "read_concurrency" => Ok(bool_term(self.options.read_concurrency)),
            "write_concurrency" if self.options.protection == Protection::Private => {
                Ok(atom("false"))
            }
            "write_concurrency" => Ok(match self.options.write_concurrency {
                WriteConcurrency::Disabled => atom("false"),
                WriteConcurrency::Enabled => atom("true"),
                WriteConcurrency::Auto => atom("auto"),
                WriteConcurrency::Fixed(requested) => {
                    let count = int_term(
                        match &self.storage {
                            Storage::Hash(storage) => storage.lock_count(),
                            _ => requested,
                        },
                        dst,
                    )?;
                    TermBuilder::new(dst)
                        .tuple(&[atom("debug_hash_fixed_number_of_locks"), count])?
                }
            }),
            "decentralized_counters" => Ok(bool_term(self.options.decentralized_counters)),
            "compressed" => Ok(bool_term(self.options.compressed)),
            "fixed" => Ok(bool_term(self.is_fixed())),
            "safe_fixed" => self.fixation_info(false, dst),
            "safe_fixed_monotonic_time" => self.fixation_info(true, dst),
            "stats" => self.stats_term(dst),
            "data" => Err(EtsError::Unsupported("ets:info data print side effect")),
            _ => Err(EtsError::BadArg),
        }
    }

    fn fixation_info<H: HeapAlloc>(&self, monotonic: bool, dst: &mut H) -> Result<Term, EtsError> {
        // Port of erts/emulator/beam/erl_db.c (safe_fixed info), OTP-29.1.1.
        let state = self.fixlock.lock().unwrap();
        if state.fixing_procs.is_empty() {
            return Ok(Term::atom(arinsal_term::atoms::FALSE));
        }
        let time = if monotonic {
            state.monotonic_time.as_ref()
        } else {
            state.system_time.as_ref()
        }
        .ok_or(EtsError::BadArg)?
        .copy_out(dst)?;
        let mut processes = Vec::new();
        for (pid, count) in state.fixing_procs.snapshot() {
            let pid = copy_term(pid, dst)?;
            let count = TermBuilder::new(dst).int_from_i128(count as i128);
            processes.push(TermBuilder::new(dst).tuple(&[pid, count])?);
        }
        let processes = TermBuilder::new(dst).list_from_iter(processes)?;
        Ok(TermBuilder::new(dst).tuple(&[time, processes])?)
    }

    /// Return the `ets:info/1` property list in OTP key order.
    pub fn info_list<H: HeapAlloc>(&self, node: Term, dst: &mut H) -> Result<Term, EtsError> {
        self.info_list_for_schedulers(node, dst, 1)
    }

    /// Return the `ets:info/1` property list using the owning scheduler count.
    pub fn info_list_for_schedulers<H: HeapAlloc>(
        &self,
        node: Term,
        dst: &mut H,
        schedulers: usize,
    ) -> Result<Term, EtsError> {
        self.info_list_with_counters(node, dst, schedulers, None)
    }

    /// The `ets:info/1` property list with `size` and `memory` from a counter snapshot.
    pub fn info_list_with_counters<H: HeapAlloc>(
        &self,
        node: Term,
        dst: &mut H,
        schedulers: usize,
        counters: Option<CounterValues>,
    ) -> Result<Term, EtsError> {
        let names = [
            "id",
            "decentralized_counters",
            "read_concurrency",
            "write_concurrency",
            "compressed",
            "memory",
            "owner",
            "heir",
            "name",
            "size",
            "node",
            "named_table",
            "type",
            "keypos",
            "protection",
        ];
        let mut items = Vec::with_capacity(names.len());
        for name in names {
            let key = Term::atom(global_atoms().intern(name).unwrap());
            let value = self.info_item_with_counters(name, node, dst, schedulers, counters)?;
            items.push(TermBuilder::new(dst).tuple(&[key, value])?);
        }
        Ok(TermBuilder::new(dst).list_from_iter(items)?)
    }

    fn stats_term<H: HeapAlloc>(&self, dst: &mut H) -> Result<Term, EtsError> {
        match &self.storage {
            Storage::Ordered(_) if self.options.write_concurrency == WriteConcurrency::Disabled => {
                Ok(Term::atom(global_atoms().intern("false").unwrap()))
            }
            Storage::Ordered(_) => {
                // Empty and small ordered_set tables with write_concurrency report
                // `{0, 1, 0}` from db_calc_stats_catree (route nodes, base nodes,
                // max depth). This storage is one tree, which matches that shape
                // until a real CA tree would split.
                let one = Term::small(1).unwrap();
                let zero = Term::small(0).unwrap();
                Ok(TermBuilder::new(dst).tuple(&[zero, one, zero])?)
            }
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
                let locks = if self.options.write_concurrency == WriteConcurrency::Disabled {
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

    /// Build the table-owned copy of one object, which needs no table state beyond the
    /// creation options: callers do it before taking the table's write lock.
    // Port of erts/emulator/beam/erl_db_hash.c (db_put_hash: the term is copied by
    // `new_dbterm` before the bucket lock is taken for set tables), OTP-29.1.1.
    pub fn prepare_object(
        options: &TableOptions,
        object: Term,
    ) -> Result<PreparedObject, EtsError> {
        let key = key_of(object, options.keypos)?;
        let hash = ets_hash(key);
        let stored = StoredObject::make(options, object)?;
        Ok(PreparedObject { stored, hash })
    }

    fn source_insert_options(&self, new_only: bool) -> SourceInsertOptions {
        SourceInsertOptions {
            table_type: self.options.table_type,
            keypos: self.options.keypos,
            compressed: self.options.compressed,
            prefix_words: 2,
            fixed: self.is_fixed(),
            new_only,
        }
    }
}

impl TableReadGuard<'_, Table> {
    fn hash_resize_state(&self) -> Option<&AtomicUsize> {
        (self.options.write_concurrency == WriteConcurrency::Auto).then(|| self.header())
    }

    /// Insert one live source term into a hash or CA-tree table under its bucket or base-node
    /// lock, so that an overwrite reuses the existing DbTerm block.
    // Port of erts/emulator/beam/erl_db_hash.c (db_put_hash) and erl_db_catree.c
    // (db_put_catree), OTP-29.1.1.
    pub fn insert_term_shared(&self, object: Term, new_only: bool) -> Result<bool, EtsError> {
        let key = key_of(object, self.options.keypos)?;
        match &self.storage {
            Storage::Hash(storage) => storage.insert_term_shared(
                object,
                key,
                ets_hash(key),
                self.source_insert_options(new_only),
                &self.fixed,
                self.hash_resize_state(),
            ),
            Storage::CATree(tree) => {
                tree.insert_term(object, key, self.options.compressed, new_only)
            }
            Storage::Ordered(_) => Err(EtsError::BadArg),
        }
    }
}

impl Table {
    /// Insert one source term under the table's exclusive lock, reusing an overwritten block as
    /// erts' `db_put_*` do.
    // Port of erts/emulator/beam/erl_db_hash.c (db_put_hash) and erl_db_tree.c
    // (db_put_tree_common), OTP-29.1.1.
    pub fn insert_term(&mut self, object: Term, new_only: bool) -> Result<bool, EtsError> {
        let key = key_of(object, self.options.keypos)?;
        let options = self.source_insert_options(new_only);
        let keypos = self.options.keypos;
        let compressed = self.options.compressed;
        match &mut self.storage {
            Storage::Hash(storage) => {
                storage.insert_term_exclusive(object, key, ets_hash(key), options)
            }
            Storage::Ordered(root) => {
                let (result, _) = root.put_term(object, key, keypos, compressed, new_only)?;
                Ok(!matches!(result, InsertResult::Exists))
            }
            Storage::CATree(tree) => tree.insert_term(object, key, compressed, new_only),
        }
    }

    /// Validate an object for this table without copying it into table storage.
    pub fn check_object(options: &TableOptions, object: Term) -> Result<(), EtsError> {
        key_of(object, options.keypos).map(|_| ())
    }

    /// Look up the key in an object without copying the object into table storage.
    pub fn member_object(&self, object: Term) -> Result<bool, EtsError> {
        self.member_object_at(object, arinsal_term::current_reader_group())
    }

    /// Look up the key in an object in reader group `group`.
    pub fn member_object_at(&self, object: Term, group: usize) -> Result<bool, EtsError> {
        let key = key_of(object, self.options.keypos)?;
        Ok(self.member_at(key, group))
    }
}

impl TableReadGuard<'_, Table> {
    /// Store a prepared object through a shared reference when the storage synchronizes its own
    /// writers (a CA tree), returning `None`; any other storage hands the object back for
    /// `insert_prepared` under the exclusive table lock.
    // Port of erts/emulator/beam/erl_db_catree.c (db_put_catree: only the route and
    // base-node locks are taken, not the table lock), OTP-29.1.1.
    pub fn insert_shared(&self, prepared: PreparedObject) -> Option<PreparedObject> {
        match &self.storage {
            Storage::CATree(tree) => {
                tree.insert(prepared.stored.tree_object());
                None
            }
            Storage::Hash(storage)
                if self.options.write_concurrency != WriteConcurrency::Disabled =>
            {
                storage.insert_shared(
                    prepared.stored.hash_object(),
                    prepared.hash,
                    self.options.table_type,
                    self.options.keypos,
                    (&self.fixed, self.hash_resize_state()),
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
        match &self.storage {
            Storage::Hash(storage) => {
                storage.delete_key_shared(
                    key,
                    ets_hash(key),
                    self.options.keypos,
                    &self.fixed,
                    self.hash_resize_state(),
                );
            }
            Storage::CATree(tree) => {
                tree.delete(key);
            }
            Storage::Ordered(_) => unreachable!("ordered trees take an exclusive table lock"),
        }
    }

    /// Delete matching copies of one object through the table's hash stripe.
    pub fn delete_object_shared(&self, object: Term) -> Result<(), EtsError> {
        let key = key_of(object, self.options.keypos)?;
        match &self.storage {
            Storage::Hash(storage) => storage.delete_object_shared(
                key,
                ets_hash(key),
                self.options.keypos,
                object,
                self.options.table_type,
                (&self.fixed, self.hash_resize_state()),
            ),
            Storage::CATree(tree) => tree.delete_object(key, object),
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
        let options = &self.options;
        if self.options.table_type == TableType::OrderedSet {
            let Storage::CATree(tree) = &self.storage else {
                unreachable!("ordered trees take an exclusive table lock");
            };
            return update_counter_catree(
                tree,
                key,
                operations,
                return_list,
                default,
                options,
                dst,
            );
        }
        if self.options.table_type != TableType::Set {
            return Err(EtsError::BadArgCause("table_type"));
        }
        let Storage::Hash(storage) = &self.storage else {
            unreachable!("a set uses hash storage");
        };
        let mut lck = None;
        let resize_state = self.hash_resize_state();
        let (result, finalized) = {
            let Some(mut handle) = storage.db_lookup_dbterm_shared(
                &mut lck,
                key,
                default,
                options,
                (&self.fixed, resize_state),
                dst,
            )?
            else {
                return Err(EtsError::BadArgCause("badkey"));
            };
            let result =
                update_counter_record(handle.record(), options, operations, return_list, dst);
            let (status, finalized) = handle.finalize(result.is_ok(), options);
            (status.and(result), finalized)
        };
        drop(lck);
        storage.db_finalize_dbterm_shared(finalized, &self.fixed, resize_state);
        result
    }
}

impl Table {
    /// Store an object built by [`Table::prepare_object`] like `insert` of a single object.
    pub fn insert_prepared(&mut self, prepared: PreparedObject) {
        self.put_hashed(prepared.stored, prepared.hash, false);
    }

    /// Store one object and return extra reductions spent comparing same-key bag objects.
    // Port of erts/emulator/beam/erl_db_hash.c (db_put_dbterm_hash), OTP-29.1.1.
    pub fn insert_prepared_counted(&mut self, prepared: PreparedObject) -> usize {
        self.put_hashed_counted(prepared.stored, prepared.hash, false)
    }

    /// Look up one already prepared key without copying the object.
    // Port of erts/emulator/beam/erl_db.c (ets_insert_new_2_dbterm_list_has_member), OTP-29.1.1.
    pub fn member_prepared(&self, prepared: &PreparedObject) -> bool {
        self.member_prepared_at(prepared, arinsal_term::current_reader_group())
    }

    /// Look up one prepared key in reader group `group`.
    pub fn member_prepared_at(&self, prepared: &PreparedObject, group: usize) -> bool {
        self.member_hashed(
            prepared.stored.key(self.options.keypos),
            prepared.hash,
            group,
        )
    }

    /// Insert a prepared object if its key has no live entry, under its hash stripe.
    // Port of erts/emulator/beam/erl_db.c (ets_insert_new_2) and
    // erl_db_hash.c (db_put_hash with key_clash_fail), OTP-29.1.1.
    pub fn insert_new_prepared(&mut self, prepared: PreparedObject) -> bool {
        let fixed = self.is_fixed();
        if let Storage::Hash(storage) = &mut self.storage {
            return storage.insert_exclusive(
                prepared.stored.hash_object(),
                prepared.hash,
                self.options.table_type,
                self.options.keypos,
                fixed,
                true,
            );
        }
        match &mut self.storage {
            Storage::Ordered(root) => {
                let key = prepared.stored.key(self.options.keypos);
                let result = root.insert_with_key(
                    prepared.stored.tree_object(),
                    key,
                    self.options.keypos,
                    true,
                );
                matches!(result, InsertResult::Inserted)
            }
            Storage::CATree(tree) => tree.insert_new(prepared.stored.tree_object()),
            Storage::Hash(_) => unreachable!("hash storage handled above"),
        }
    }
}

impl TableReadGuard<'_, Table> {
    /// Insert a prepared object if its key has no live entry, under its hash stripe or CA-tree
    /// base-node lock.
    // Port of erts/emulator/beam/erl_db.c (ets_insert_new_2), OTP-29.1.1.
    pub fn insert_new_prepared_shared(&self, prepared: PreparedObject) -> Result<bool, EtsError> {
        match &self.storage {
            Storage::Hash(storage) => Ok(storage.insert_shared(
                prepared.stored.hash_object(),
                prepared.hash,
                self.options.table_type,
                self.options.keypos,
                (&self.fixed, self.hash_resize_state()),
                true,
            )),
            Storage::CATree(tree) => Ok(tree.insert_new(prepared.stored.tree_object())),
            Storage::Ordered(_) => Err(EtsError::BadArg),
        }
    }
}

impl Table {
    /// Insert one or several objects. Validation and copying finish before mutation.
    pub fn insert(&mut self, objects: &[Term]) -> Result<(), EtsError> {
        if let [object] = objects {
            self.insert_term(*object, false)?;
            return Ok(());
        }
        for &object in objects {
            key_of(object, self.options.keypos)?;
        }
        for &object in objects {
            let hash = ets_hash(key_of(object, self.options.keypos)?);
            self.put_hashed(StoredObject::make(&self.options, object)?, hash, false);
        }
        Ok(())
    }

    fn put_hashed(&mut self, object: StoredObject, hash: u64, new_only: bool) {
        let _ = self.put_hashed_counted(object, hash, new_only);
    }

    fn put_hashed_counted(&mut self, object: StoredObject, hash: u64, new_only: bool) -> usize {
        let keypos = self.options.keypos;
        let fixed = self.is_fixed();
        match &mut self.storage {
            Storage::Ordered(root) => {
                root.insert(object.tree_object(), keypos);
                0
            }
            Storage::CATree(tree) => {
                tree.insert(object.tree_object());
                0
            }
            Storage::Hash(storage) => {
                let (accepted, extra_reds) = storage.insert_exclusive_counted(
                    object.hash_object(),
                    hash,
                    self.options.table_type,
                    keypos,
                    fixed,
                    new_only,
                );
                debug_assert!(accepted || new_only);
                extra_reds
            }
        }
    }

    /// Whether another operation must be helped to completion before this table may be used.
    pub fn is_busy(&self) -> bool {
        self.status & DB_BUSY != 0
    }

    /// Whether this table still owns the calling process's list-insert continuation.
    // Port of erts/emulator/beam/erl_db.c (ets_insert_2_list_driver), OTP-29.1.1.
    pub fn has_insert_continuation(&self, outcome: &InsertOutcome) -> bool {
        matches!(&self.busy, Some(BusyOp::InsertList(ctx)) if Arc::ptr_eq(&ctx.outcome, outcome))
    }

    fn set_busy(&mut self, busy: Option<BusyOp>) {
        self.status &= !(DB_BUSY | DB_PROTECTION);
        if busy.is_some() {
            self.status |= DB_BUSY;
        } else if !self.is_detached() {
            self.status |= self.options.protection.status_bits();
        }
        self.busy = busy;
    }

    /// Mark the table busy while `garbage` is released by whoever uses it next.
    // Port of erts/emulator/beam/erl_db.c (ets_internal_delete_all_2), OTP-29.1.1.
    pub fn begin_busy_delete_all(&mut self, garbage: Garbage) {
        self.set_busy(Some(BusyOp::DeleteAll(garbage)));
    }

    /// Install the remaining objects of a trapping list insert, which other processes then help
    /// insert. Returns the slot the result is published in.
    // Port of erts/emulator/beam/erl_db.c (ets_insert_2_list_driver installs
    // `continuation_ctx`), OTP-29.1.1.
    pub fn begin_busy_insert_list(
        &mut self,
        pending: std::collections::VecDeque<PreparedObject>,
        member_cursor: Option<usize>,
        destroy_copied: bool,
        outcome: InsertOutcome,
    ) {
        self.set_busy(Some(BusyOp::InsertList(InsertListCtx {
            pending,
            member_cursor,
            destroy_copied,
            outcome,
        })));
    }
}

impl TableWriteGuard<'_, Table> {
    /// Do a slice of the busy operation. `reds` counts down by the work done (a negative value
    /// on return means the slice ran out). Returns whether the table is usable again.
    // Port of erts/emulator/beam/erl_db.c (delete_all_objects_continue) and
    // :2161-2200 (ets_insert_2_list_continuation), OTP-29.1.1.
    pub fn continue_busy(&mut self, reds: &mut isize, group: usize) -> bool {
        let Some(op) = self.busy.take() else {
            return true;
        };
        match op {
            BusyOp::DeleteAll(mut garbage) => {
                if self.free_garbage(&mut garbage, reds) {
                    self.set_busy(None);
                    true
                } else {
                    self.busy = Some(BusyOp::DeleteAll(garbage));
                    false
                }
            }
            BusyOp::InsertList(mut ctx) => {
                const ITERATIONS_PER_RED: isize = 8;
                let mut loops = (*reds).max(0) * ITERATIONS_PER_RED;
                if let Some(mut index) = ctx.member_cursor {
                    while index < ctx.pending.len() {
                        loops -= 1;
                        if loops <= 0 {
                            ctx.member_cursor = Some(index);
                            *reds = loops / ITERATIONS_PER_RED;
                            self.busy = Some(BusyOp::InsertList(ctx));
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
                            self.busy = Some(BusyOp::InsertList(ctx));
                            return false;
                        }
                        drop(ctx.pending.pop_front());
                    }
                    *reds = loops / ITERATIONS_PER_RED;
                    ctx.outcome.store(2, AtomicOrdering::Release);
                    self.set_busy(None);
                    return true;
                }
                while !ctx.pending.is_empty() {
                    loops -= 1;
                    if loops <= 0 {
                        *reds = loops / ITERATIONS_PER_RED;
                        self.busy = Some(BusyOp::InsertList(ctx));
                        return false;
                    }
                    let prepared = ctx.pending.pop_front().unwrap();
                    let extra_reds = self.insert_prepared_counted(prepared);
                    loops -= 1 + extra_reds as isize;
                    if loops <= 0 {
                        *reds = loops / ITERATIONS_PER_RED;
                        self.busy = Some(BusyOp::InsertList(ctx));
                        return false;
                    }
                }
                *reds = loops / ITERATIONS_PER_RED;
                if ctx.pending.is_empty() {
                    ctx.outcome.store(1, AtomicOrdering::Release);
                    self.set_busy(None);
                    true
                } else {
                    *reds = -1;
                    self.busy = Some(BusyOp::InsertList(ctx));
                    false
                }
            }
        }
    }
}

impl Table {
    /// Whether any of the prepared objects has a key already in the table.
    // Port of erts/emulator/beam/erl_db.c (ets_insert_new_2_dbterm_list_has_member),
    // OTP-29.1.1.
    pub fn any_member_prepared(&self, prepared: &[PreparedObject]) -> bool {
        self.any_member_prepared_at(prepared, arinsal_term::current_reader_group())
    }

    /// Whether any prepared key is present, in reader group `group`.
    pub fn any_member_prepared_at(&self, prepared: &[PreparedObject], group: usize) -> bool {
        prepared.iter().any(|object| {
            self.member_hashed(object.stored.key(self.options.keypos), object.hash, group)
        })
    }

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
            key_of(object, self.options.keypos)?;
        }
        for &object in objects {
            if self.member_at(key_of(object, self.options.keypos)?, group) {
                return Ok(false);
            }
        }
        let mut prepared = Vec::with_capacity(objects.len());
        for &object in objects {
            prepared.push(StoredObject::make(&self.options, object)?);
        }
        for object in prepared {
            let hash = ets_hash(object.key(self.options.keypos));
            self.put_hashed(object, hash, single);
        }
        Ok(true)
    }

    /// Visit every live object stored under `key` before releasing its bucket lock.
    fn try_for_matching(
        &self,
        key: Term,
        mut visit: impl FnMut(&StoredTerm) -> Result<(), EtsError>,
    ) -> Result<usize, EtsError> {
        let mut count = 0;
        match &self.storage {
            Storage::Ordered(root) => {
                if let Some(object) = Node::get(root, key, self.options.keypos) {
                    visit(object)?;
                    count = 1;
                }
            }
            Storage::CATree(tree) => {
                count = tree.with_matching(key, |object| {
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
                        if node.prefix.hvalue() == hash
                            && exact_eq(node.key(self.options.keypos), key)
                        {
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
        match &self.storage {
            Storage::Ordered(root) => Ok(match Node::get(root, key, self.options.keypos) {
                Some(object) => object.copy_cons(self.options.keypos, dst)?,
                None => Term::NIL,
            }),
            Storage::CATree(tree) => tree.lookup_list_at(key, group, dst),
            Storage::Hash(storage) => {
                let hash = ets_hash(key);
                if self.options.table_type == TableType::Set {
                    return storage.with_objects_hash_at(hash, group, |mut objects| match objects
                        .find(|object| {
                            object.prefix.hvalue() == hash
                                && exact_eq(object.key(self.options.keypos), key)
                        }) {
                        Some(object) => object.copy_cons(self.options.keypos, dst),
                        None => Ok(Term::NIL),
                    });
                }
                storage.with_objects_hash_at(hash, group, |objects| {
                    let sizing = objects;
                    let size = sizing
                        .filter(|object| {
                            object.prefix.hvalue() == hash
                                && exact_eq(object.key(self.options.keypos), key)
                        })
                        .map(|object| object.alloc_words() + 2)
                        .sum();
                    let mut heap = HeapReservation::new(dst, size);
                    let mut list = Term::NIL;
                    for object in objects {
                        if object.prefix.hvalue() == hash
                            && exact_eq(object.key(self.options.keypos), key)
                        {
                            let copied =
                                object.copy_out_for_lookup(self.options.keypos, &mut heap)?;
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
        match &self.storage {
            Storage::Ordered(root) => Node::get(root, key, self.options.keypos)
                .map(|object| object.copy_out(dst))
                .transpose(),
            Storage::CATree(tree) => tree.lookup_one_at(key, group, dst),
            Storage::Hash(storage) => {
                let hash = ets_hash(key);
                storage.with_objects_hash_at(hash, group, |mut objects| {
                    objects
                        .find(|object| {
                            object.prefix.hvalue() == hash
                                && exact_eq(object.key(self.options.keypos), key)
                        })
                        .map(|object| object.copy_out(dst))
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
        match &self.storage {
            Storage::Ordered(root) => {
                if let Some(object) = Node::get(root, key, self.options.keypos) {
                    objects.push(object.copy_out(dst)?);
                }
            }
            Storage::CATree(tree) => objects.extend(tree.lookup(key, group, dst)?),
            Storage::Hash(storage) => {
                let first = objects.len();
                storage.with_objects_hash_at(hash, group, |bucket| {
                    for object in bucket {
                        if object.prefix.hvalue() == hash
                            && exact_eq(object.key(self.options.keypos), key)
                        {
                            objects.push(object.copy_out(dst)?);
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
        match &self.storage {
            Storage::Ordered(root) => Node::get(root, key, self.options.keypos).is_some(),
            Storage::Hash(storage) => storage.with_objects_hash_at(hash, group, |objects| {
                objects.into_iter().any(|object| {
                    object.prefix.hvalue() == hash && exact_eq(object.key(self.options.keypos), key)
                })
            }),
            Storage::CATree(tree) => tree.member_at(key, group),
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
            found.push(object.copy_element_out(position - 1, dst)?);
            Ok(())
        })?;
        if count == 0 {
            // Port of erts/emulator/beam/erl_db.c (DB_ERROR_BADKEY), OTP-29.1.1.
            return Err(EtsError::BadArgCause("badkey"));
        }
        // Hash buckets are traversed newest-first; `lookup/2` reverses that
        // order before returning bag entries, and `lookup_element/3` must do
        // the same so callers observe the same clause order.
        if matches!(&self.storage, Storage::Hash(_)) {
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
        let Storage::Hash(storage) = &self.storage else {
            let values = self.lookup_element(key, position, dst)?;
            return Ok(TermBuilder::new(dst).list_from_iter(values)?);
        };
        let hash = ets_hash(key);
        let mut list = Term::NIL;
        let mut found = false;
        storage.with_objects_hash_at(hash, group, |objects| {
            for object in objects {
                if object.prefix.hvalue() == hash && exact_eq(object.key(self.options.keypos), key)
                {
                    found = true;
                    let element = object.copy_element_out(position - 1, dst)?;
                    list = TermBuilder::new(dst).cons(element, list);
                }
            }
            Ok::<_, EtsError>(())
        })?;
        if found {
            Ok(list)
        } else {
            // Port of erts/emulator/beam/erl_db.c (DB_ERROR_BADKEY), OTP-29.1.1.
            Err(EtsError::BadArgCause("badkey"))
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
        match &self.storage {
            Storage::Hash(storage) => {
                let hash = ets_hash(key);
                storage.with_objects_hash_at(hash, group, |mut objects| {
                    objects
                        .find(|object| {
                            object.prefix.hvalue() == hash
                                && exact_eq(object.key(self.options.keypos), key)
                        })
                        .ok_or(EtsError::BadArgCause("badkey"))?
                        .copy_element_out(position - 1, dst)
                })
            }
            Storage::Ordered(root) => Node::get(root, key, self.options.keypos)
                .ok_or(EtsError::BadArgCause("badkey"))?
                .copy_element_out(position - 1, dst),
            Storage::CATree(tree) => tree.lookup_element_at(key, position - 1, group, dst),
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

    /// Delete every object with this key.
    pub fn delete_key(&mut self, key: Term) {
        let fixed = self.is_fixed();
        match &mut self.storage {
            Storage::Ordered(root) => drop(root.linkout(key, self.options.keypos)),
            Storage::CATree(tree) => tree.delete(key),
            Storage::Hash(storage) => {
                storage.delete_key_exclusive(key, ets_hash(key), self.options.keypos, fixed)
            }
        }
    }

    /// Delete an exact object, including duplicate copies for `duplicate_bag`.
    pub fn delete_object(&mut self, object: Term) -> Result<(), EtsError> {
        let key = key_of(object, self.options.keypos)?;
        let fixed = self.is_fixed();
        match &mut self.storage {
            Storage::Ordered(root) => {
                root.remove_matching(key, self.options.keypos, |found| {
                    found.exact_eq_term(object)
                });
            }
            Storage::CATree(tree) => tree.delete_object(key, object),
            Storage::Hash(storage) => storage.delete_object_exclusive(
                key,
                ets_hash(key),
                self.options.keypos,
                object,
                self.options.table_type,
                fixed,
            ),
        }
        Ok(())
    }
}

impl<'a> TableWriteGuard<'a, Table> {
    fn hash_resize_state(&self) -> Option<&'a AtomicUsize> {
        (self.options.write_concurrency == WriteConcurrency::Auto).then(|| self.header())
    }

    /// Detach every object for incremental release, leaving the table empty. `whole` also
    /// takes the pseudo-deleted objects of a table that is being deleted.
    ///
    /// Port of erts/emulator/beam/erl_db_hash.c (db_delete_all_objects_hash) and
    /// erl_db_tree.c (db_free_table_continue_tree), OTP-29.1.1.
    pub fn take_garbage(&mut self, whole: bool) -> Garbage {
        let fixed = self.is_fixed();
        let read_concurrency = self.options.read_concurrency;
        let resize_state = self.hash_resize_state();
        match &mut self.storage {
            Storage::Ordered(root) => {
                Garbage(GarbageKind::Tree(root.take().0.into_iter().collect()))
            }
            Storage::CATree(tree) => Garbage(GarbageKind::Tree(tree.take_all())),
            Storage::Hash(storage) => {
                // A fixed table keeps its objects pseudo-deleted in place: `free_garbage` marks
                // them a slice at a time (db_mark_all_deleted_hash).
                if !whole && fixed {
                    return Garbage(GarbageKind::Mark);
                }
                let garbage = storage.take_garbage(read_concurrency, resize_state);
                storage.reset_nitems();
                storage.reset_object_memory();
                Garbage(GarbageKind::Hash(garbage))
            }
        }
    }

    /// Release `garbage` taken from this table within `reds` reductions. Returns whether all of
    /// it is released.
    pub fn free_garbage(&mut self, garbage: &mut Garbage, reds: &mut isize) -> bool {
        // Port of erts/emulator/beam/erl_db_hash.c (db_delete_all_objects_hash): the
        // mark-or-free decision is retaken on every continuation, so an unfix in between turns
        // the rest into a plain release.
        let fixed = self.is_fixed();
        let read_concurrency = self.options.read_concurrency;
        let resize_state = self.hash_resize_state();
        if let GarbageKind::Mark = &mut garbage.0
            && let Storage::Hash(storage) = &mut self.storage
        {
            if fixed {
                const LOOPS_PER_REDUCTION: isize = 8;
                let mut loops = (*reds).max(0) * LOOPS_PER_REDUCTION;
                if !storage.mark_deleted_from(&mut loops) {
                    *reds = -1;
                    return false;
                }
                *reds = loops.max(0) / LOOPS_PER_REDUCTION;
                return true;
            }
            let released = storage.take_garbage(read_concurrency, resize_state);
            storage.reset_nitems();
            garbage.0 = GarbageKind::Hash(released);
        }
        garbage.step(reds)
    }

    /// Remove every object.
    pub fn delete_all_objects(&mut self) {
        let fixed = self.is_fixed();
        let read_concurrency = self.options.read_concurrency;
        let resize_state = self.hash_resize_state();
        match &mut self.storage {
            Storage::Ordered(root) => drop(root.take()),
            Storage::CATree(tree) => tree.clear(),
            Storage::Hash(storage) => {
                if fixed {
                    storage.mark_all_deleted();
                    storage.reset_nitems();
                } else {
                    storage.clear_buckets(read_concurrency, resize_state);
                    storage.reset_nitems();
                    storage.reset_object_memory();
                }
            }
        }
    }
}

impl Table {
    /// Replace the table access and heir settings used by `ets:setopts/2`.
    ///
    /// Port of erts/emulator/beam/erl_db.c (`ets_setopts_2`), OTP-29.1.1.
    pub fn set_access_options(
        &mut self,
        protection: Option<Protection>,
        heir: Option<Option<Heir>>,
    ) -> Result<(), EtsError> {
        if let Some(heir) = heir {
            match heir {
                Some(mut heir) => {
                    let data = StoredTerm::copy(heir.data)?;
                    heir.data = data.term();
                    self._heir_data = Some(data);
                    self.options.heir = Some(heir);
                }
                None => {
                    self._heir_data = None;
                    self.options.heir = None;
                }
            }
        }
        if let Some(protection) = protection {
            self.options.protection = protection;
            if self.status & DB_PROTECTION != 0 {
                self.status = (self.status & !DB_PROTECTION) | protection.status_bits();
            }
        }
        Ok(())
    }

    /// Raw first key for runtime table walkers that bypass protection checks.
    ///
    /// Port of erts/emulator/beam/erl_db_hash.c and erl_db_tree.c raw-first,
    /// OTP-29.1.1.
    pub fn raw_first<H: HeapAlloc>(&self, dst: &mut H) -> Result<Option<Term>, EtsError> {
        if let Storage::Hash(storage) = &self.storage {
            return storage
                .raw_first(self.options.keypos)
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
        if let Storage::Hash(storage) = &self.storage {
            return storage
                .raw_next(key, self.options.keypos)?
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
        match &self.storage {
            Storage::Hash(storage) => {
                let hash = ets_hash(key);
                storage.with_raw_objects_hash(hash, |objects| {
                    for object in objects {
                        if object.prefix.hvalue() == hash
                            && exact_eq(object.key(self.options.keypos), key)
                        {
                            binaries.extend(object.refc_binaries(dst)?);
                        }
                    }
                    Ok::<_, EtsError>(())
                })?;
            }
            Storage::Ordered(root) => {
                if let Some(object) = Node::get(root, key, self.options.keypos) {
                    binaries.extend(object.refc_binaries(dst)?);
                }
            }
            Storage::CATree(tree) => {
                binaries = tree.binary_info(key, dst)?;
            }
        }
        Ok(binaries)
    }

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
        let fixed = self.is_fixed();
        if let Storage::Hash(storage) = &mut self.storage {
            return storage.take_exclusive(
                key,
                ets_hash(key),
                self.options.keypos,
                self.options.table_type,
                fixed,
                dst,
            );
        }
        let result = self.lookup_at(key, group, dst)?;
        self.delete_key(key);
        Ok(result)
    }

    /// Copy the objects at a slot as an ETS list.
    pub fn slot<H: HeapAlloc>(&self, index: usize, dst: &mut H) -> Result<Option<Term>, EtsError> {
        match &self.storage {
            Storage::Ordered(root) => {
                // Port of erts/emulator/beam/erl_db_tree.c (db_slot_tree_common), OTP-29.1.1.
                if index > root.count() {
                    return Err(EtsError::BadArg);
                }
                if index == root.count() {
                    return Ok(None);
                }
                match root.slot_search(index + 1) {
                    dbterm::SlotSearch::Found(object) => {
                        let object = object.copy_out(dst)?;
                        Ok(Some(TermBuilder::new(dst).list_from_iter([object])?))
                    }
                    dbterm::SlotSearch::EndOfTable => Ok(None),
                    dbterm::SlotSearch::Out => Err(EtsError::BadArg),
                }
            }
            Storage::CATree(tree) => {
                if index > tree.count() {
                    return Err(EtsError::BadArg);
                }
                let Some(object) = tree.nth(index, dst)? else {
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
                    objects.push(object.copy_out(dst)?);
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
        let Storage::Ordered(root) = &self.storage else {
            if let Storage::CATree(tree) = &self.storage {
                return tree.next(key, false, dst);
            }
            return self.hash_next(key, dst);
        };
        Ok(root
            .find_next_prev(key, false, self.options.keypos)
            .map(|object| copy_term(object.key(self.options.keypos), dst))
            .transpose()?)
    }

    fn hash_next<H: HeapAlloc>(&self, key: Term, dst: &mut H) -> Result<Option<Term>, EtsError> {
        let Storage::Hash(storage) = &self.storage else {
            unreachable!();
        };
        let keypos = self.options.keypos;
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
        let Storage::Ordered(root) = &self.storage else {
            if let Storage::CATree(tree) = &self.storage {
                return tree.next(key, true, dst);
            }
            return self.hash_next(key, dst);
        };
        Ok(root
            .find_next_prev(key, true, self.options.keypos)
            .map(|object| copy_term(object.key(self.options.keypos), dst))
            .transpose()?)
    }

    /// First or last key in an ordered table.
    pub fn edge<H: HeapAlloc>(&self, last: bool, dst: &mut H) -> Result<Option<Term>, EtsError> {
        let Storage::Ordered(root) = &self.storage else {
            if let Storage::CATree(tree) = &self.storage {
                return tree.edge(last, dst);
            }
            let Storage::Hash(storage) = &self.storage else {
                unreachable!();
            };
            return Ok(storage
                .with_first_from_slot(0, |object| copy_term(object.key(self.options.keypos), dst))
                .transpose()?);
        };
        root.prime_stack(last);
        let mut node = root.link().as_deref();
        let mut found = None;
        while let Some(current) = node {
            found = Some(current.key(self.options.keypos));
            node = if last {
                current.prefix.right.as_deref()
            } else {
                current.prefix.left.as_deref()
            };
        }
        found.map(|key| Ok(copy_term(key, dst)?)).transpose()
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
        if let Storage::CATree(tree) = &self.storage {
            return tree.walk(false, dst);
        }
        if let Storage::Hash(storage) = &self.storage {
            // Port of erts/emulator/beam/erl_db_hash.c (db_select_chunk_hash),
            // reached by ets:tab2list/1 through ets:match_object/2.
            let mut objects = Vec::new();
            storage.try_for_each_value(|object| {
                objects.push(object.copy_out(dst)?);
                Ok::<_, EtsError>(())
            })?;
            objects.reverse();
            return Ok(objects);
        }
        match &self.storage {
            Storage::Ordered(root) => {
                let mut objects = Vec::new();
                Node::walk_each(root, &mut |object| {
                    objects.push(object.copy_out(dst)?);
                    Ok(())
                })?;
                Ok(objects)
            }
            Storage::CATree(_) | Storage::Hash(_) => unreachable!("storage handled above"),
        }
    }

    /// Fix one process node under the table read lock. Returns whether it added a process node.
    // Port of erts/emulator/beam/erl_db.c (`fix_table_locked`), OTP-29.1.1.
    pub fn fix_table_for_at(
        &self,
        pid: Term,
        system_time: Term,
        monotonic_time: Term,
        process: &mut raw::ProcessFixations,
    ) -> Result<bool, EtsError> {
        if !matches!(pid.identity(), Some(Identity::Pid { .. })) {
            return Err(EtsError::BadArg);
        }
        let mut state = self.fixlock.lock().unwrap();
        if state.fixing_procs.is_empty() {
            state.system_time = Some(StoredTerm::copy(system_time)?);
            state.monotonic_time = Some(StoredTerm::copy(monotonic_time)?);
        }
        self.fixed.fetch_add(1, AtomicOrdering::AcqRel);
        let node = state.fixing_procs.fix(pid, self.btid);
        if node.is_some() {
            self.counters().add(MEM_COUNTER_ID, FIXATION_SIZE_WORDS);
        }
        drop(state);
        if let Some(node) = node {
            process.insert(node);
        }
        Ok(node.is_some())
    }

    /// Fix or unfix one process node while its table and PSD locks are held.
    // Port of erts/emulator/beam/erl_db.c (`fix_table_locked`, `unfix_table_locked`),
    // OTP-29.1.1.
    pub fn safe_fixtable_for_at(
        &mut self,
        pid: Term,
        fixed: bool,
        system_time: Term,
        monotonic_time: Term,
        process: &mut raw::ProcessFixations,
    ) -> Result<(), EtsError> {
        if fixed {
            return self
                .fix_table_for_at(pid, system_time, monotonic_time, process)
                .map(|_| ());
        }
        if self.release_fixation(pid, process)?
            && let Storage::Hash(storage) = &mut self.storage
        {
            let fixed = &self.fixed;
            storage.unfix(|| fixed.load(AtomicOrdering::Acquire) != 0);
        }
        Ok(())
    }
}

impl TableReadGuard<'_, Table> {
    /// Release a process fixation under the shared lock of a fine-locked hash table.
    // Port of erts/emulator/beam/erl_db.c (unfix_table_locked), OTP-29.1.1.
    pub fn unfix_table_for_shared(
        &self,
        pid: Term,
        process: &mut raw::ProcessFixations,
    ) -> Result<(), EtsError> {
        if self.release_fixation(pid, process)? {
            self.unfix_hash();
        }
        Ok(())
    }
}

impl Table {
    /// Release a fixation at the end of a read BIF, using its existing table lock.
    // Port of erts/emulator/beam/erl_db.c:5194 (unfix_table_locked), OTP-29.1.1.
    pub fn unfix_table_read_locked(
        table: TableReadGuard<'_, Self>,
        pid: Term,
        process: &mut raw::ProcessFixations,
    ) -> Result<(), EtsError> {
        table.release_fixation(pid, process)?;
        let Storage::Hash(hash) = &table.storage else {
            return Ok(());
        };
        if !table.is_fixed() && hash.has_fixed_deletions() {
            if table.options.is_fine_locked_hash() {
                table.unfix_hash();
            } else {
                let mut table = table.unlock_and_write();
                if !table.is_busy() && !table.is_detached() {
                    let Table { fixed, storage, .. } = &mut *table;
                    let Storage::Hash(hash) = storage else {
                        unreachable!("the table type cannot change while unfixing it");
                    };
                    hash.unfix(|| fixed.load(AtomicOrdering::Acquire) != 0);
                }
            }
        }
        Ok(())
    }

    /// Pin the hash buckets for the duration of a fine-locked traversal.
    // Port of erts/emulator/beam/erl_db.c (local_fix_table), OTP-29.1.1.
    pub fn local_fix_hash(&self) {
        self.fixed.fetch_add(1, AtomicOrdering::AcqRel);
    }
}

impl TableReadGuard<'_, Table> {
    /// Release the hash traversal's local fixation before releasing the table lock.
    // Port of erts/emulator/beam/erl_db.c (local_unfix_table), OTP-29.1.1.
    pub fn local_unfix_hash(&self) {
        if self.fixed.fetch_sub(1, AtomicOrdering::AcqRel) == 1 {
            self.unfix_hash();
        }
    }

    fn unfix_hash(&self) {
        if let Storage::Hash(storage) = &self.storage {
            hash::HashTableWrite::FineLocked(storage, self.hash_resize_state())
                .unfix(|| self.is_fixed());
        }
    }
}

impl Table {
    fn release_fixation(
        &self,
        pid: Term,
        process: &mut raw::ProcessFixations,
    ) -> Result<bool, EtsError> {
        if !matches!(pid.identity(), Some(Identity::Pid { .. })) {
            return Err(EtsError::BadArg);
        }
        let mut state = self.fixlock.lock().unwrap();
        if let Some(removed_fixation) = state.fixing_procs.unfix(pid, process) {
            let fixed = self.fixed.fetch_sub(1, AtomicOrdering::AcqRel) - 1;
            if removed_fixation {
                self.counters().add(MEM_COUNTER_ID, -FIXATION_SIZE_WORDS);
            }
            if state.fixing_procs.is_empty() {
                state.system_time = None;
                state.monotonic_time = None;
            }
            return Ok(fixed == 0);
        }
        Ok(false)
    }

    /// Release the node one exiting process owns on this table.
    /// Unlink all table-side fixation nodes and leave their process nodes for cleanup.
    fn detach_fixations(&mut self) -> Vec<raw::DetachedFixation> {
        let mut state = self.fixlock.lock().unwrap();
        let detached = state.fixing_procs.detach_all();
        self.counters().add(
            MEM_COUNTER_ID,
            -(detached.len() as isize) * FIXATION_SIZE_WORDS,
        );
        let count = self.fixed.swap(0, AtomicOrdering::AcqRel);
        if count > 0 {
            if let Storage::Hash(storage) = &mut self.storage {
                let fixed_count = &self.fixed;
                storage.unfix(|| fixed_count.load(AtomicOrdering::Acquire) != 0);
            }
            state.system_time = None;
            state.monotonic_time = None;
        }
        detached
    }

    /// Finish process-exit cleanup after the process PSD node was unlinked.
    // Port of erts/emulator/beam/erl_db.c (`proc_cleanup_fixed_table`), OTP-29.1.1.
    fn release_exit_fixation(&mut self, address: usize) -> usize {
        let mut state = self.fixlock.lock().unwrap();
        let count = state.fixing_procs.cleanup_exit(address);
        if count > 0 {
            self.counters().add(MEM_COUNTER_ID, -FIXATION_SIZE_WORDS);
        }
        let fixed = self.fixed.fetch_sub(count, AtomicOrdering::AcqRel) - count;
        if fixed == 0 {
            if let Storage::Hash(storage) = &mut self.storage {
                let fixed_count = &self.fixed;
                storage.unfix(|| fixed_count.load(AtomicOrdering::Acquire) != 0);
            }
            state.system_time = None;
            state.monotonic_time = None;
        }
        1
    }

    /// Current fixation count.
    pub fn fixation_count(&self) -> usize {
        self.fixed_count()
    }

    /// Apply tuple element replacements to a set object, or to `default` (with the
    /// requested key) when the key is absent. A `None` entry is a malformed
    /// `{Pos, Value}` or list tail. Returns `false` for a missing key without default.
    ///
    /// Port of erts/emulator/beam/erl_db.c (do_update_element), OTP-29.1.1.
    pub fn update_element<H: HeapAlloc>(
        &mut self,
        key: Term,
        updates: &[Option<(usize, Term)>],
        default: Option<Term>,
        heap: &mut H,
    ) -> Result<bool, EtsError> {
        if !matches!(
            self.options.table_type,
            TableType::Set | TableType::OrderedSet
        ) {
            // DB_ERROR_BADPARAM reaches the plain `BIF_ERROR(p, BADARG)` here.
            return Err(EtsError::BadArg);
        }
        let options = self.options;
        match &mut self.storage {
            Storage::Hash(storage) => {
                let (result, finalized) = {
                    let Some(mut handle) =
                        storage.db_lookup_dbterm(key, default, &options, &self.fixed, heap)?
                    else {
                        return Ok(false);
                    };
                    let result = update_element_record(handle.record(), updates, options);
                    let (status, finalized) = handle.finalize(result.is_ok(), &options);
                    (status.and(result), finalized)
                };
                storage.db_finalize_dbterm(finalized, &self.fixed, options.keypos);
                result.map(|_| true)
            }
            Storage::Ordered(root) => {
                let Some(mut handle) = root.db_lookup_dbterm(key, default, &options, None, heap)?
                else {
                    return Ok(false);
                };
                let result = update_element_record(handle.record(), updates, options);
                handle
                    .finalize(result.is_ok(), &options)
                    .and(result)
                    .map(|()| true)
            }
            Storage::CATree(tree) => {
                update_element_catree(tree, key, updates, default, options, heap)
            }
        }
    }
}

impl TableReadGuard<'_, Table> {
    /// Apply tuple element replacements under the hash stripe or CA-tree base lock.
    pub fn update_element_shared<H: HeapAlloc>(
        &self,
        key: Term,
        updates: &[Option<(usize, Term)>],
        default: Option<Term>,
        heap: &mut H,
    ) -> Result<bool, EtsError> {
        match (&self.storage, self.options.table_type) {
            (Storage::Hash(storage), TableType::Set) => {
                let mut lck = None;
                let resize_state = self.hash_resize_state();
                let (result, finalized) = {
                    let Some(mut handle) = storage.db_lookup_dbterm_shared(
                        &mut lck,
                        key,
                        default,
                        &self.options,
                        (&self.fixed, resize_state),
                        heap,
                    )?
                    else {
                        return Ok(false);
                    };
                    let result = update_element_record(handle.record(), updates, self.options);
                    let (status, finalized) = handle.finalize(result.is_ok(), &self.options);
                    (status.and(result), finalized)
                };
                drop(lck);
                storage.db_finalize_dbterm_shared(finalized, &self.fixed, resize_state);
                result.map(|_| true)
            }
            (Storage::CATree(tree), TableType::OrderedSet) => {
                update_element_catree(tree, key, updates, default, self.options, heap)
            }
            _ => Err(EtsError::BadArg),
        }
    }

    /// Return and remove all objects at a key while holding its write stripe.
    pub fn take_shared<H: HeapAlloc>(&self, key: Term, dst: &mut H) -> Result<Vec<Term>, EtsError> {
        let Storage::Hash(storage) = &self.storage else {
            return Err(EtsError::BadArg);
        };
        storage.take_shared(
            key,
            ets_hash(key),
            self.options.keypos,
            self.options.table_type,
            (&self.fixed, self.hash_resize_state()),
            dst,
        )
    }
}

impl Table {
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
        let options = &self.options;
        if !matches!(options.table_type, TableType::Set | TableType::OrderedSet) {
            return Err(EtsError::BadArgCause("table_type"));
        }
        match &mut self.storage {
            Storage::Hash(storage) => {
                let (result, finalized) = {
                    let Some(mut handle) =
                        storage.db_lookup_dbterm(key, default, options, &self.fixed, dst)?
                    else {
                        return Err(EtsError::BadArgCause("badkey"));
                    };
                    let result = update_counter_record(
                        handle.record(),
                        options,
                        operations,
                        return_list,
                        dst,
                    );
                    let (status, finalized) = handle.finalize(result.is_ok(), options);
                    (status.and(result), finalized)
                };
                storage.db_finalize_dbterm(finalized, &self.fixed, options.keypos);
                result
            }
            Storage::Ordered(root) => {
                let mut handle = root
                    .db_lookup_dbterm(key, default, options, None, dst)?
                    .ok_or(EtsError::BadArgCause("badkey"))?;
                let result =
                    update_counter_record(handle.record(), options, operations, return_list, dst);
                handle.finalize(result.is_ok(), options).and(result)
            }
            Storage::CATree(tree) => {
                update_counter_catree(tree, key, operations, return_list, default, options, dst)
            }
        }
    }

    /// Evaluate a compiled match specification on table objects.
    pub fn select<H: HeapAlloc>(
        &self,
        program: &match_spec::MatchProgram,
        reverse: bool,
        dst: &mut H,
    ) -> Result<Vec<Term>, EtsError> {
        self.select_limit(program, reverse, usize::MAX, dst)
    }

    /// Evaluate ETS selection with VM process context for `self` and trace values.
    pub fn select_with_context<H: HeapAlloc, C: match_spec::MatchContext>(
        &self,
        program: &match_spec::MatchProgram,
        reverse: bool,
        dst: &mut H,
        context: &C,
    ) -> Result<Vec<Term>, EtsError> {
        self.select_chunk_with_context(
            program,
            reverse,
            arinsal_term::MAX_SMALL as usize,
            dst,
            context,
        )
        .map(|batch| batch.rows)
    }

    /// Return variable bindings for each object matching a pattern.
    pub fn match_pattern<H: HeapAlloc>(
        &self,
        pattern: Term,
        dst: &mut H,
    ) -> Result<Vec<Term>, EtsError> {
        let program = match_spec::MatchProgram::from_pattern(pattern, false)?;
        self.select(&program, false, dst)
    }

    /// Return objects matching a pattern.
    pub fn match_object<H: HeapAlloc>(
        &self,
        pattern: Term,
        dst: &mut H,
    ) -> Result<Vec<Term>, EtsError> {
        let program = match_spec::MatchProgram::from_pattern(pattern, true)?;
        self.select(&program, false, dst)
    }

    /// Start a limited selection; the page can be resumed after table writes.
    pub fn select_chunk<H: HeapAlloc>(
        &self,
        program: &match_spec::MatchProgram,
        reverse: bool,
        limit: usize,
        dst: &mut H,
    ) -> Result<SelectBatch, EtsError> {
        self.select_chunk_with_context(program, reverse, limit, dst, &match_spec::EmptyContext)
    }

    /// Start chunked selection with VM process context.
    pub fn select_chunk_with_context<H: HeapAlloc, C: match_spec::MatchContext>(
        &self,
        program: &match_spec::MatchProgram,
        reverse: bool,
        limit: usize,
        dst: &mut H,
        context: &C,
    ) -> Result<SelectBatch, EtsError> {
        if limit == 0 || limit > i64::MAX as usize {
            return Err(EtsError::BadArg);
        }
        let mut heap = VecHeap::new();
        let program_ref = program.reference(&mut heap);
        self.select_chunk_continue_with_context(
            program,
            SelectContinuation {
                tid: self.tid(),
                program_ref,
                limit,
                reverse,
                last_key: None,
                end_condition: Term::NIL,
                slot: 0,
                rest: Vec::new(),
                started: false,
                _heap: heap,
            },
            dst,
            context,
        )
    }

    /// Start `select_reverse/3` with ordered tables traversed backwards.
    pub fn select_reverse_chunk<H: HeapAlloc>(
        &self,
        program: &match_spec::MatchProgram,
        limit: usize,
        dst: &mut H,
    ) -> Result<SelectBatch, EtsError> {
        self.select_chunk(program, true, limit, dst)
    }

    /// Compile a `match/3` pattern and return its first page with the program.
    pub fn match_chunk<H: HeapAlloc>(
        &self,
        pattern: Term,
        limit: usize,
        dst: &mut H,
    ) -> Result<(match_spec::MatchProgram, SelectBatch), EtsError> {
        let program = match_spec::MatchProgram::from_pattern(pattern, false)?;
        let page = self.select_chunk(&program, false, limit, dst)?;
        Ok((program, page))
    }

    /// Compile a `match_object/3` pattern and return its first page with the program.
    pub fn match_object_chunk<H: HeapAlloc>(
        &self,
        pattern: Term,
        limit: usize,
        dst: &mut H,
    ) -> Result<(match_spec::MatchProgram, SelectBatch), EtsError> {
        let program = match_spec::MatchProgram::from_pattern(pattern, true)?;
        let page = self.select_chunk(&program, false, limit, dst)?;
        Ok((program, page))
    }

    /// Resume a limited selection using an owned or decoded continuation.
    pub fn select_chunk_continue<H: HeapAlloc>(
        &self,
        program: &match_spec::MatchProgram,
        continuation: SelectContinuation,
        dst: &mut H,
    ) -> Result<SelectBatch, EtsError> {
        self.select_chunk_continue_with_context(
            program,
            continuation,
            dst,
            &match_spec::EmptyContext,
        )
    }

    /// Resume chunked selection with VM process context.
    pub fn select_chunk_continue_with_context<H: HeapAlloc, C: match_spec::MatchContext>(
        &self,
        program: &match_spec::MatchProgram,
        mut continuation: SelectContinuation,
        dst: &mut H,
        context: &C,
    ) -> Result<SelectBatch, EtsError> {
        if continuation.tid != self.tid()
            || !program.matches_reference(continuation.program_ref)
            || continuation.limit == 0
        {
            return Err(EtsError::BadArg);
        }
        let limit = continuation.limit;
        if self.is_hash() {
            let mut got = continuation.rest.len();
            let mut accum =
                TermBuilder::new(&mut continuation._heap).list_from_slice(&continuation.rest)?;
            let mut slot = continuation.started.then_some(continuation.slot);
            loop {
                let (end, matches, matched) = self.db_select_hash_with_context(
                    program,
                    slot,
                    Chunk {
                        size: limit,
                        held: got,
                    },
                    accum,
                    &mut continuation._heap,
                    context,
                )?;
                if let Some(next) = end.trap_slot {
                    slot = Some(next);
                    accum = matches;
                    got = matched;
                    continue;
                }
                let matches = term_sequence(matches).ok_or(EtsError::BadArg)?;
                let excess = matched.saturating_sub(limit);
                let (rest, page) = matches.split_at(excess);
                continuation.rest = rest.to_vec();
                if slot.is_some() {
                    continuation.rest.reverse();
                }
                continuation.slot = end.chunk_slot.unwrap_or(usize::MAX);
                continuation.started = true;
                let rows = page
                    .iter()
                    .map(|&result| copy_term(result, dst))
                    .collect::<Result<Vec<_>, _>>()?;
                let more = !continuation.rest.is_empty() || end.chunk_slot.is_some();
                return Ok(SelectBatch {
                    continuation: more.then_some(continuation),
                    rows,
                });
            }
        }
        let mut accum = Term::NIL;
        let mut got = 0;
        let mut after = continuation.last_key;
        loop {
            let (end, matches, matched) = self.db_select_tree_with_context(
                program,
                continuation.reverse,
                after,
                (limit, got, accum),
                dst,
                context,
            )?;
            if after.is_none() {
                continuation.end_condition = copy_term(end.end_condition, &mut continuation._heap)?;
            }
            let mut next = None;
            if let Some(key) = end.resume_key
                && (matched == limit
                    || after.is_none()
                    || !past_end_condition(
                        continuation.end_condition,
                        continuation.reverse,
                        key.term(),
                    ))
            {
                next = Some(copy_term(key.term(), &mut continuation._heap)?);
                if matched < limit {
                    after = next;
                    accum = matches;
                    got = matched;
                    continue;
                }
            }
            continuation.last_key = next;
            let mut rows = term_sequence(matches).ok_or(EtsError::BadArg)?;
            rows.reverse();
            return Ok(SelectBatch {
                continuation: next.is_some().then_some(continuation),
                rows,
            });
        }
    }

    /// Return up to `limit` match results, stopping ordered range traversal early.
    pub fn select_limit<H: HeapAlloc>(
        &self,
        program: &match_spec::MatchProgram,
        reverse: bool,
        limit: usize,
        dst: &mut H,
    ) -> Result<Vec<Term>, EtsError> {
        self.select_chunk(
            program,
            reverse,
            limit.min(arinsal_term::MAX_SMALL as usize),
            dst,
        )
        .map(|batch| batch.rows)
    }

    /// Count objects selected by a match specification.
    pub fn select_count_chunk(
        &self,
        program: &match_spec::MatchProgram,
        budget: usize,
    ) -> Result<CountBatch, EtsError> {
        if budget == 0 {
            return Err(EtsError::BadArg);
        }
        let mut heap = VecHeap::new();
        let program_ref = program.reference(&mut heap);
        self.select_count_continue(
            program,
            CountContinuation {
                tid: self.tid(),
                program_ref,
                total: 0,
                last_key: None,
                slot: None,
                end_condition: Term::NIL,
                _heap: heap,
            },
            budget,
        )
    }

    /// Resume an internal `select_count` traversal cycle.
    pub fn select_count_continue(
        &self,
        program: &match_spec::MatchProgram,
        mut continuation: CountContinuation,
        budget: usize,
    ) -> Result<CountBatch, EtsError> {
        if budget == 0
            || continuation.tid != self.tid()
            || !program.matches_reference(continuation.program_ref)
        {
            return Err(EtsError::BadArg);
        }
        let budget = isize::try_from(budget).unwrap_or(isize::MAX);
        let more = if self.is_hash() {
            let (end, count) =
                self.db_select_count_hash_budget(program, continuation.slot, budget)?;
            continuation.total += count;
            continuation.slot = end.trap_slot;
            continuation.slot.is_some()
        } else {
            let (end, count) =
                self.db_select_count_tree_budget(program, continuation.last_key, budget)?;
            continuation.total += count;
            if continuation.last_key.is_none() {
                continuation.end_condition = copy_term(end.end_condition, &mut continuation._heap)?;
            }
            let resume = end.resume_key.filter(|key| {
                continuation.last_key.is_none()
                    || !past_end_condition(continuation.end_condition, true, key.term())
            });
            continuation.last_key = resume
                .map(|key| copy_term(key.term(), &mut continuation._heap))
                .transpose()?;
            continuation.last_key.is_some()
        };
        let count = continuation.total;
        Ok(CountBatch {
            count,
            continuation: more.then_some(continuation),
        })
    }

    /// Count objects selected by a match specification.
    // Port of erts/emulator/beam/erl_db_hash.c (db_select_count_hash),
    // erl_db_tree.c (db_select_count_tree), OTP-29.1.1.
    pub fn select_count(&self, program: &match_spec::MatchProgram) -> Result<usize, EtsError> {
        let budget = TREE_SELECT_ITERATIONS as usize;
        let mut batch = self.select_count_chunk(program, budget)?;
        while let Some(continuation) = batch.continuation {
            batch = self.select_count_continue(program, continuation, budget)?;
        }
        Ok(batch.count)
    }

    /// Delete objects selected by a match specification and return the count.
    // Port of erts/emulator/beam/erl_db_hash.c (db_select_delete_hash),
    // erl_db_tree.c (db_select_delete_tree), OTP-29.1.1.
    pub fn select_delete(&mut self, program: &match_spec::MatchProgram) -> Result<usize, EtsError> {
        let mut total = 0;
        if self.is_hash() {
            let mut slot = None;
            loop {
                let (end, changed) =
                    self.hash_modify_cycle(program, SelectModify::Delete, slot, 0, 0, total)?;
                total += changed;
                let Some(next) = end.trap_slot else {
                    return Ok(total);
                };
                slot = Some(next);
            }
        }
        let mut cursor: Option<SavedKey> = None;
        let mut end_condition = Term::NIL;
        loop {
            let (end, bound) = self.tree_modify_cycle(
                program,
                SelectModify::Delete,
                cursor.as_ref().map(|key| (key.term(), end_condition)),
            )?;
            total += end.changed;
            let Some(next) = end.resume_key else {
                return Ok(total);
            };
            cursor = Some(next);
            end_condition = bound;
        }
    }

    /// Replace each selected object in place; the match specification must keep keys.
    ///
    /// Port of erts/emulator/beam/erl_db.c (ets_select_replace_2) and
    /// erl_db_hash.c (select_replace_on_match_res), OTP-29.1.1.
    pub fn select_replace(
        &mut self,
        program: &match_spec::MatchProgram,
    ) -> Result<usize, EtsError> {
        if self.options.table_type == TableType::Bag {
            return Err(EtsError::BadArgCause("table_type"));
        }
        let mut total = 0;
        if self.is_hash() {
            let mut slot = None;
            loop {
                let (end, changed) =
                    self.hash_modify_cycle(program, SelectModify::Replace, slot, 0, 0, total)?;
                total += changed;
                let Some(next) = end.trap_slot else {
                    return Ok(total);
                };
                slot = Some(next);
            }
        }
        let mut cursor: Option<SavedKey> = None;
        let mut end_condition = Term::NIL;
        loop {
            let (end, bound) = self.tree_modify_cycle(
                program,
                SelectModify::Replace,
                cursor.as_ref().map(|key| (key.term(), end_condition)),
            )?;
            total += end.changed;
            let Some(next) = end.resume_key else {
                return Ok(total);
            };
            cursor = Some(next);
            end_condition = bound;
        }
    }
}

/// Storage detached from a table, released a slice of reductions at a time.
pub struct Garbage(GarbageKind);

enum GarbageKind {
    /// Hash buckets.
    Hash(HashGarbage),
    /// A fixed hash table whose objects are being pseudo-deleted; resume state lives in `tb->fixdel`.
    Mark,
    /// Tree nodes still to be freed.
    Tree(Vec<TreeDbTerm>),
}

impl Garbage {
    /// Nothing left to release.
    pub fn empty() -> Self {
        Self(GarbageKind::Tree(Vec::new()))
    }

    /// Release up to `reds` reductions of work, counting down below zero when it ran out.
    /// Returns whether everything is released.
    ///
    /// Port of erts/emulator/beam/erl_db_tree.c (do_free_tree_continue) and
    /// erl_db_hash.c (db_free_table_continue_hash), OTP-29.1.1.
    pub fn step(&mut self, reds: &mut isize) -> bool {
        match &mut self.0 {
            GarbageKind::Hash(garbage) => garbage.step(reds),
            // Marked by `Table::free_garbage`, which owns the table.
            GarbageKind::Mark => true,
            GarbageKind::Tree(stack) => {
                while let Some(mut node) = stack.pop() {
                    stack.extend(node.prefix.left.take());
                    stack.extend(node.prefix.right.take());
                    drop(node);
                    *reds -= 1;
                    if *reds < 0 {
                        return false;
                    }
                }
                true
            }
        }
    }
}

/// Access to the process-global ETS metadata and scheduler table lists.
#[derive(Default)]
pub struct Db;

/// Standalone ETS with a single scheduler's table list.
pub struct Registry {
    db: Db,
    tables: SchedulerTables,
}

/// `sizeof(pthread_mutex_t)` in words. erts' `ethr_mutex` wraps a pthread mutex, and the
/// queue lock inside every own-implementation `ethr_rwmutex` is one too (erts/include/
/// internal/ethr_mutex.h: `ETHR_MTX_QLOCK_TYPE__`, ethread.h: `ETHR_USE_OWN_RWMTX_IMPL__`).
/// macOS: 64 bytes; glibc aarch64: 48; glibc x86_64: 40.
const PTHREAD_MUTEX_WORDS: usize = if cfg!(target_os = "macos") {
    8
} else if cfg!(target_arch = "aarch64") {
    6
} else {
    5
};
/// Words one pthread mutex is smaller than on macOS, where the constants in
/// `memory_words_for_schedulers` were measured.
const MUTEX_SHRINK: usize = 8 - PTHREAD_MUTEX_WORDS;
/// `DbTableCommon` (erl_db_util.h) holds two such locks: `rwlock` and `fixlock`.
const TABLE_HEADER_SHRINK: usize = 2 * MUTEX_SHRINK;
/// A CA tree base node (erl_db_catree.h) adds one more: its `erts_rwmtx_t lock`.
const CATREE_BASE_SHRINK: usize = MUTEX_SHRINK;

/// A table identity backed by its nullable magic-binary table pointer.
///
/// Port of erts/emulator/beam/erl_db.c (`tid2tab`, `btid2tab`), OTP-29.1.1.
#[derive(Clone)]
pub struct SharedTable(arinsal_term::MagicBin);

/// The nullable `DbTable *` carried by an ETS tid magic binary.
// Port of erts/emulator/beam/erl_db.c (`make_btid`, `btid2tab`), OTP-29.1.1.
#[repr(transparent)]
struct TableReference {
    table: raw::TablePointer,
}

/// A detached table retained until its incremental storage release is complete.
///
/// The magic binary is only the table identity; this retained allocation is handed to the
/// scheduler's thread-progress later-op after `free_table_continue` unlinks the owner list.
pub struct DeletingTable {
    tid: Tid,
    table: Arc<TableLock>,
}

impl DeletingTable {
    /// The magic table identity passed through `free_table_continue`.
    pub fn tid(&self) -> &Tid {
        &self.tid
    }

    /// The scheduler that holds the list reference and the table to unlink.
    // Port of erts/emulator/beam/erl_db.c (delete_sched_table), OTP-29.1.1.
    pub fn scheduler_table(&self) -> (usize, Arc<TableLock>) {
        (
            arinsal_erts_process::unique::ref_numbers_thr_id(self.table.btid.id()),
            Arc::clone(&self.table),
        )
    }

    /// Transfer the final table reference to its `free_dbtable` later-op.
    // Port of erts/emulator/beam/erl_db.c (`table_dec_refc`, `schedule_free_dbtable`), OTP-29.1.1.
    pub fn into_later_op(self) -> (*mut (), *mut arinsal_thr_progress::ErtsThrPrgrLaterOp) {
        let Self { tid: _, table } = self;
        raw::defer_table_drop(table)
    }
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
        options: TableOptions,
        frequent_read: bool,
        refn: Option<[u32; 3]>,
    ) -> Result<(Self, Arc<TableLock>), EtsError> {
        let (table, magic) = Table::new(options, refn)?;
        let table = Arc::new(TableLock::new(table, frequent_read, magic.clone()));
        magic
            .downcast_ref::<TableReference>()
            .expect("a table tid magic binary has its indirection payload")
            .table
            .store(Some(&table));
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
        self.0
            .downcast_ref::<TableReference>()
            .is_some_and(|reference| !reference.table.is_null())
    }

    fn table_address(&self) -> usize {
        self.table_ref()
            .map_or(0, |table| std::ptr::from_ref(table) as usize)
    }

    fn table_ref(&self) -> Option<&TableLock> {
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
    type Target = TableLock;

    fn deref(&self) -> &TableLock {
        self.table_ref()
            .expect("a table lock requires a live magic indirection")
    }
}
/// A table rwmutex. erts selects its frequent-reader implementation when either
/// `DB_FINE_LOCKED` or `DB_FREQ_READ` is set.
///
/// Port of erts/emulator/beam/erl_db.c (`db_init_lock`) and :446-500 (`db_lock`),
/// OTP-29.1.1.
// Port of erts/emulator/beam/erl_db_util.h (DbTableCommon), OTP-29.1.1.
#[repr(C)]
pub struct TableLock {
    /// `DbTable.common.all`, changed only by the creating scheduler.
    all: raw::TableListLinks,
    /// `DbTable.common.owned`, changed under the owning process STATUS lock.
    owned: raw::TableListLinks,
    /// `DbTableHash.lock_array_resize_state` lives in the table allocation outside the exclusive
    /// borrow protecting the table payload, so `DB_HASH_ADAPT_NUMBER_OF_LOCKS` can read it first.
    lock: rwmtx::RwMtxLock<Table, AtomicUsize>,
    /// The options the table was created with, readable without taking the table lock. The
    /// type, key position, compression and write concurrency never change; the name and the
    /// protection do, so callers needing those read the table itself.
    creation: TableOptions,
    /// `DbTable.common.the_name`, read by the creating scheduler without the table lock.
    name: std::sync::atomic::AtomicU32,
    /// `DbTable.common.btid`: released after table storage and locks during `free_dbtable`.
    btid: MagicBin,
    /// Embedded node for `schedule_free_dbtable` after owner unlink.
    retire_lop: arinsal_thr_progress::ErtsThrPrgrLaterOp,
}

/// Shared access to a live table.
pub type TableReadGuard<'a, T> = rwmtx::RwMtxReadGuard<'a, T, AtomicUsize>;

/// Exclusive access to a live table.
pub type TableWriteGuard<'a, T> = rwmtx::RwMtxWriteGuard<'a, T, AtomicUsize>;

impl TableLock {
    /// Retain `DbTable.common.btid` for a list insert that can yield before locking the table.
    // Port of erts/emulator/beam/erl_db.c (ets_insert_2_list_driver), OTP-29.1.1.
    pub fn tid(&self) -> Tid {
        Tid::from_magic(self.btid.clone())
    }

    /// The creation options (see the field note for which of them may be stale).
    pub fn options(&self) -> &TableOptions {
        &self.creation
    }

    /// Current name of the table, also available to the scheduler table listing.
    pub fn name(&self) -> Atom {
        Atom(self.name.load(AtomicOrdering::Relaxed))
    }

    /// Publish the new name under the table write lock and both name-bucket locks.
    /// Returns `None` when a concurrent rename changed the old name of a table identified by tid.
    // Port of erts/emulator/beam/erl_db.c (ets_rename_2), OTP-29.1.1.
    pub fn rename_locked(
        &self,
        table: &Table,
        old_name: Option<Atom>,
        new_name: Atom,
        _name_locks: &raw::RenameNameLocks,
    ) -> Result<Option<bool>, EtsError> {
        let named = table.options.named_table;
        if named {
            if old_name != Some(self.name()) {
                return Ok(None);
            }
            if !raw::insert_named_tab(new_name, self, true) {
                return Err(EtsError::NameTaken);
            }
            assert!(raw::remove_named_tab(old_name.expect("named table")));
        }
        self.name.store(new_name.0, AtomicOrdering::Relaxed);
        Ok(Some(named))
    }

    fn new(table: Table, frequent_read: bool, btid: MagicBin) -> Self {
        Self {
            all: raw::TableListLinks::new(),
            owned: raw::TableListLinks::new(),
            btid,
            retire_lop: arinsal_thr_progress::ErtsThrPrgrLaterOp::new(),
            creation: table.options,
            name: std::sync::atomic::AtomicU32::new(table.options.name.0),
            lock: rwmtx::RwMtxLock::with_header(
                table,
                AtomicUsize::new(raw::hash_table::RESIZE_NORMAL),
                frequent_read,
            ),
        }
    }

    /// Lock the table for reading, in the calling thread's reader group.
    pub fn read(&self) -> TableReadGuard<'_, Table> {
        self.lock.read()
    }

    /// Lock the table for reading in reader group `group`, the scheduler id of the caller.
    #[inline]
    pub fn read_at(&self, group: usize) -> TableReadGuard<'_, Table> {
        self.lock.read_at(group)
    }

    /// Lock the table for writing.
    pub fn write(&self) -> TableWriteGuard<'_, Table> {
        self.lock.write()
    }

    /// Service a pending auto hash lock-array adjustment before acquiring a BIF's table lock.
    // Port of erts/emulator/beam/erl_db_hash.h (DB_HASH_ADAPT_NUMBER_OF_LOCKS) and
    // erl_db_hash.c (db_hash_adapt_number_of_locks), OTP-29.1.1.
    #[inline]
    pub fn adapt_hash_locks(&self) {
        if self.creation.table_type != TableType::OrderedSet
            && self.creation.write_concurrency == WriteConcurrency::Auto
            && self.lock.header().load(AtomicOrdering::Relaxed) != raw::hash_table::RESIZE_NORMAL
        {
            self.adapt_number_of_locks();
        }
    }

    #[cold]
    fn adapt_number_of_locks(&self) {
        let mut table = self.write();
        let fixed = table.is_fixed();
        let Storage::Hash(hash) = &mut table.storage else {
            unreachable!("only hash tables adapt their bucket locks");
        };
        let old =
            hash.adapt_number_of_locks(self.lock.header(), fixed, self.creation.read_concurrency);
        drop(table);
        drop(old);
    }
}

impl Drop for TableLock {
    fn drop(&mut self) {
        // Port of erts/emulator/beam/erl_db.c::free_dbtable: `btid` is released only after
        // `tid_clear` nulled its non-owning table pointer and the table lock/storage are done.
        assert!(
            self.btid
                .downcast_ref::<TableReference>()
                .is_some_and(|reference| reference.table.is_null())
        );
        self.all.clear();
        self.owned.clear();
    }
}

impl Db {
    /// Start the emulator's registry; `meta_name_tab` must already be set up by [`init_db`].
    pub const fn new() -> Self {
        Self
    }

    /// Create a table with scheduler reference numbers and link it into its owner's list before
    /// publishing its name. `save_owner` is false only when the name already exists and the
    /// just-created table must be removed from that list.
    // Port of erts/emulator/beam/erl_db.c (db_create_table) and erl_binary.h
    // (erts_create_magic_binary_x), OTP-29.1.1.
    pub fn create_with_magic_ref_numbers(
        &self,
        tables: &SchedulerTables,
        cursor: &mut EtsAllCursor,
        options: TableOptions,
        refn: [u32; 3],
        mut owner_tables: impl FnMut(&TableLock, bool) -> Result<(), EtsError>,
    ) -> Result<Tid, EtsError> {
        self.create_inner(tables, cursor, options, Some(refn), |_, table, save| {
            owner_tables(table, save)
        })
    }

    fn create_inner<F>(
        &self,
        tables: &SchedulerTables,
        cursor: &mut EtsAllCursor,
        mut options: TableOptions,
        refn: Option<[u32; 3]>,
        mut owner_tables: F,
    ) -> Result<Tid, EtsError>
    where
        F: FnMut(&Tid, &TableLock, bool) -> Result<(), EtsError>,
    {
        options.normalize_erts_lock_flags()?;
        let (shared, table_lock) = SharedTable::new(
            options,
            options.read_concurrency || options.write_concurrency != WriteConcurrency::Disabled,
            refn,
        )?;
        tables.save_sched_table(&table_lock);
        let tid = Tid(shared.clone());
        if let Err(error) = owner_tables(&tid, &table_lock, true) {
            // Creation rollback never publishes the table to BIF callers.
            shared.clear_table_pointer();
            tables.remove_sched_table(&table_lock, cursor);
            return Err(error);
        }
        if options.named_table && !raw::insert_named_tab(options.name, &table_lock, false) {
            // Creation rollback never publishes the table to BIF callers.
            shared.clear_table_pointer();
            tables.remove_sched_table(&table_lock, cursor);
            owner_tables(&tid, &table_lock, false)?;
            return Err(EtsError::NameTaken);
        }
        Ok(tid)
    }

    /// The shared handle of a live table.
    // Port of erts/emulator/beam/erl_db.c (`tid2tab`, `btid2tab`): the magic binary's nullable
    // pointer resolves the separately referenced table allocation.
    pub fn shared<'a>(&self, tid: &'a Tid) -> Result<&'a SharedTable, EtsError> {
        let table = tid.0.table_ref().ok_or(EtsError::NoTable)?;
        if table.read().is_detached() {
            return Err(EtsError::NoTable);
        }
        Ok(&tid.0)
    }

    /// The reference term of a live table (erts `make_tid`).
    pub fn tid_term<H: HeapAlloc>(&self, tid: &Tid, dst: &mut H) -> Result<Term, EtsError> {
        let table = self.get_shared(tid)?;
        let term = tid.0.to_term(dst);
        drop(table);
        Ok(term)
    }

    /// Lock a table exclusively while ETS hash storage is stripe-owned.
    pub fn get<'a>(&self, tid: &'a Tid) -> Result<TableWriteGuard<'a, Table>, EtsError> {
        let table = tid.0.table_ref().ok_or(EtsError::NoTable)?;
        let table = table.write();
        if table.is_detached() {
            return Err(EtsError::NoTable);
        }
        Ok(table)
    }

    /// Lock a table for a fine-grained key read.
    // Port of erts/emulator/beam/erl_db.c (db_lock read mode), OTP-29.1.1.
    pub fn get_shared<'a>(&self, tid: &'a Tid) -> Result<TableReadGuard<'a, Table>, EtsError> {
        let table_lock = tid.0.table_ref().ok_or(EtsError::NoTable)?;
        let table = table_lock.read();
        if table.is_detached() {
            return Err(EtsError::NoTable);
        }
        // Port of erts/emulator/beam/erl_db.c (handle_lacking_permission, DB_BUSY).
        if table.is_busy() {
            return Err(EtsError::Busy);
        }
        Ok(table)
    }

    /// Lock a table for writing.
    pub fn get_mut<'a>(&self, tid: &'a Tid) -> Result<TableWriteGuard<'a, Table>, EtsError> {
        let table_lock = tid.0.table_ref().ok_or(EtsError::NoTable)?;
        let table = table_lock.write();
        if table.is_detached() {
            return Err(EtsError::NoTable);
        }
        if table.is_busy() {
            return Err(EtsError::Busy);
        }
        Ok(table)
    }

    /// Set CA-tree internal state for a table identity.
    pub fn debug_set_catree_mode(&self, tid: &Tid, random: bool, on: bool) -> bool {
        self.get(tid).is_ok_and(|table| {
            if random {
                table.debug_random_split_join(on)
            } else {
                table.debug_force_split(on)
            }
        })
    }

    /// Remove a table from the registry and return its storage, to be released incrementally,
    /// with the number of fixations it dropped.
    ///
    /// Port of erts/emulator/beam/erl_db.c (ets_delete_1: DB_DELETE status, name removal,
    /// free_fixations_locked) up to the free_table_continue call, OTP-29.1.1.
    /// The owner-list reference remains until `free_table_continue` completes.
    pub fn detach(
        &self,
        tid: &Tid,
        delete_sched_table: impl FnOnce(&DeletingTable),
    ) -> Result<(Garbage, usize, Vec<raw::DetachedFixation>, DeletingTable), EtsError> {
        let table_lock = tid.0.table_ref().ok_or(EtsError::NoTable)?;
        let mut table = table_lock.write();
        if table.is_detached() {
            return Err(EtsError::NoTable);
        }
        table.mark_deleted();
        Ok(self.detach_locked(table_lock, table, delete_sched_table))
    }

    /// Clear a table's identity and detach its storage while the deleting process holds LCK_WRITE.
    // Port of erts/emulator/beam/erl_db.c (ets_delete_1, tid_clear), OTP-29.1.1.
    pub fn detach_locked<'a>(
        &self,
        table_lock: &'a TableLock,
        mut table: TableWriteGuard<'a, Table>,
        delete_sched_table: impl FnOnce(&DeletingTable),
    ) -> (Garbage, usize, Vec<raw::DetachedFixation>, DeletingTable) {
        let tid = table_lock.tid();
        let deleting = DeletingTable {
            tid,
            table: raw::retain_table(table_lock),
        };
        if table.options.named_table {
            // Port of erl_db.c (remove_named_tab), OTP-29.1.1. A rename takes the name
            // lock first, so release the table lock before waiting on a busy name lock.
            let name = table_lock.name();
            let lock = raw::meta_name_tab_lock(name);
            let _name_lock = match lock.try_lock() {
                Some(lock) => lock,
                None => {
                    drop(table);
                    let lock = lock.lock();
                    table = table_lock.write();
                    lock
                }
            };
            assert!(raw::remove_named_tab(name));
        }
        table._heir_data = None;
        table.options.heir = None;
        let fixations = table.detach_fixations();
        let fixation_nodes = fixations.len();
        deleting.tid.0.clear_table_pointer();
        delete_sched_table(&deleting);
        let garbage = table.take_garbage(true);
        drop(table);
        (garbage, fixation_nodes, fixations, deleting)
    }

    /// The tables of one owner's list, oldest first, from the head its
    /// `ERTS_PSD_ETS_OWNED_TABLES` slot holds.
    // Port of erts/emulator/beam/erl_db.c (`DbTable.common.owned` list), OTP-29.1.1.
    pub fn owned_by(&self, first: Option<OwnedTable>) -> Vec<Tid> {
        let Some(head) = first else {
            return Vec::new();
        };
        let mut owned = Vec::new();
        let mut table = head.clone();
        loop {
            owned.push(table.tid());
            let Some(next) = table.0.owned.next() else {
                break;
            };
            let next = OwnedTable::from_arc(next);
            if Arc::ptr_eq(&next.0, &head.0) {
                break;
            }
            table = next;
        }
        owned
    }

    /// `save_owned_table(p, tb)`: link `tb` last into the circular list of the process whose
    /// `ERTS_PSD_ETS_OWNED_TABLES` slot is `first`. The caller holds that process's
    /// ERTS_PROC_LOCK_STATUS.
    // Port of erts/emulator/beam/erl_db.c:628-650 (save_owned_table), OTP-29.1.1.
    pub fn save_owned_table(
        first: &mut Option<OwnedTable>,
        table: &TableLock,
    ) -> Result<(), EtsError> {
        let table_arc = raw::retain_table(table);
        if let Some(head) = first.as_ref() {
            let head_table = head.0.as_ref();
            let tail_table = head_table.owned.prev().ok_or(EtsError::NoTable)?;
            tail_table.owned.set_next(Some(&table_arc));
            head_table.owned.set_prev(Some(&table_arc));
            table.owned.set_prev(Some(&tail_table));
            table.owned.set_next(Some(&head.0));
        } else {
            table.owned.set_prev(Some(&table_arc));
            table.owned.set_next(Some(&table_arc));
            *first = Some(OwnedTable::from_arc(table_arc));
        }
        Ok(())
    }

    /// `delete_owned_table(p, tb)`: unlink `tb` from the list of the process whose
    /// `ERTS_PSD_ETS_OWNED_TABLES` slot is `first`, moving the head on when it was first. The
    /// caller holds that process's ERTS_PROC_LOCK_STATUS.
    // Port of erts/emulator/beam/erl_db.c:652-680 (delete_owned_table), OTP-29.1.1.
    pub fn delete_owned_table(
        first: &mut Option<OwnedTable>,
        table: &TableLock,
    ) -> Result<(), EtsError> {
        Self::delete_owned_table_for_table(first, table)
    }

    /// Unlink the deleting `DbTable` after its tid pointer has been cleared.
    // Port of erts/emulator/beam/erl_db.c (`free_table_continue`, `delete_owned_table`), OTP-29.1.1.
    pub fn delete_deleting_table(
        first: &mut Option<OwnedTable>,
        deleting: &DeletingTable,
    ) -> Result<(), EtsError> {
        Self::delete_owned_table(first, &deleting.table)
    }

    fn delete_owned_table_for_table(
        first: &mut Option<OwnedTable>,
        table: &TableLock,
    ) -> Result<(), EtsError> {
        let prev = table.owned.prev().ok_or(EtsError::NoTable)?;
        let next = table.owned.next().ok_or(EtsError::NoTable)?;
        if std::ptr::eq(next.as_ref(), table) {
            debug_assert!(std::ptr::eq(prev.as_ref(), table));
            debug_assert!(
                first
                    .as_ref()
                    .is_some_and(|head| std::ptr::eq(head.0.as_ref(), table))
            );
            *first = None;
        } else {
            prev.owned.set_next(Some(&next));
            next.owned.set_prev(Some(&prev));
            if first
                .as_ref()
                .is_some_and(|head| std::ptr::eq(head.0.as_ref(), table))
            {
                *first = Some(OwnedTable::from_arc(Arc::clone(&next)));
            }
        }
        table.owned.clear();
        Ok(())
    }

    /// Rename a table, updating the named-table index.
    ///
    /// Unnamed tables only change the name reported by `ets:info/2`. They are
    /// not registered, so the new name may collide with another table's name.
    pub fn rename(&self, tid: &Tid, name: Atom) -> Result<(), EtsError> {
        let table_lock = tid.0.table_ref().ok_or(EtsError::NoTable)?;
        loop {
            let old = table_lock.options().named_table.then(|| table_lock.name());
            let name_locks = raw::RenameNameLocks::lock(old, name);
            table_lock.adapt_hash_locks();
            let table = table_lock.write();
            if table.is_detached() {
                return Err(EtsError::NoTable);
            }
            if table_lock
                .rename_locked(&table, old, name, &name_locks)?
                .is_some()
            {
                return Ok(());
            }
        }
    }

    /// Release every fixation in the exiting process's `ERTS_PSD_ETS_FIXED_TABLES` list.
    // Port of erts/emulator/beam/erl_db.c (`free_fixations_op`, `erts_db_process_exiting`).
    pub fn release_fixations(&self, process: &mut raw::ProcessFixations) -> usize {
        let mut work = 0;
        while let Some(fixation) = process.take_first() {
            let tid = Tid::from_magic(fixation.table.clone());
            if let Ok(mut table) = self.get(&tid) {
                work += table.release_exit_fixation(fixation.address);
            } else {
                raw::FixingProcs::free_detached(fixation.address);
                work += 1;
            }
        }
        work
    }
}

impl Registry {
    /// Create a thread-local scheduler table list. Concurrent table access must take place
    /// on threads registered with the runtime's thread progress.
    pub fn new() -> Self {
        Self {
            db: {
                raw::init_db();
                Db
            },
            tables: SchedulerTables::default(),
        }
    }

    /// Create a table and reserve its name if requested.
    pub fn create(&mut self, options: TableOptions) -> Result<Tid, EtsError> {
        self.db.create_inner(
            &self.tables,
            &mut EtsAllCursor::default(),
            options,
            None,
            |_, _, _| Ok(()),
        )
    }

    /// Unlink the table from the local scheduler and begin releasing its storage.
    pub fn detach(
        &mut self,
        tid: &Tid,
    ) -> Result<(Garbage, usize, Vec<raw::DetachedFixation>, DeletingTable), EtsError> {
        let tables = &self.tables;
        self.db.detach(tid, |deleting| {
            tables.remove_sched_table(&deleting.table, &mut EtsAllCursor::default());
        })
    }

    /// Remove a table from standalone ETS.
    pub fn delete(&mut self, tid: &Tid) -> Result<(), EtsError> {
        self.detach(tid).map(|_| ())
    }

    /// The table count on the local scheduler.
    pub fn table_count(&self) -> usize {
        self.tables.table_count()
    }

    /// Enumerate live table identities on the local scheduler.
    pub fn all(&self) -> Vec<Tid> {
        let mut tables = Vec::with_capacity(self.table_count());
        self.tables.foreach_table(|table| tables.push(table.tid()));
        tables
    }
}

impl std::ops::Deref for Registry {
    type Target = Db;

    fn deref(&self) -> &Self::Target {
        &self.db
    }
}

impl std::ops::DerefMut for Registry {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.db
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

impl Default for Registry {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod registry_tests {
    use super::*;

    fn options() -> TableOptions {
        TableOptions {
            name: global_atoms().intern("registry_test").unwrap(),
            named_table: false,
            table_type: TableType::Set,
            keypos: 1,
            protection: Protection::Protected,
            owner: Term::NIL,
            heir: None,
            read_concurrency: false,
            write_concurrency: WriteConcurrency::Disabled,
            decentralized_counters: false,
            compressed: false,
        }
    }

    #[test]
    fn magic_tid_is_the_table_handle_and_deletion_tombstones_it() {
        let _registration = arinsal_difftest::register_ets_test_thread();
        let mut registry = Registry::new();
        let stale = registry.create(options()).unwrap();
        let mut heap = VecHeap::new();
        let term = registry.tid_term(&stale, &mut heap).unwrap();
        assert_eq!(Tid::from_term(term), Some(stale.clone()));
        assert!(registry.shared(&stale).is_ok());
        registry.delete(&stale).unwrap();
        assert_eq!(registry.table_count(), 0);
        assert!(matches!(registry.get(&stale), Err(EtsError::NoTable)));
        assert!(Tid::from_term(term).is_some());
        assert!(Tid::is_reference(term));
        assert_eq!(stale.address(), 0);
        let next = registry.create(options()).unwrap();
        assert_ne!(stale, next);
    }

    #[test]
    fn named_table_is_published_after_owner_link_callback() {
        let _registration = arinsal_difftest::register_ets_test_thread();
        let name = global_atoms().intern("registry_named_publish").unwrap();
        let mut options = options();
        options.named_table = true;
        options.name = name;
        let registry = Registry::new();
        let tid = registry
            .db
            .create_inner(
                &registry.tables,
                &mut EtsAllCursor::default(),
                options,
                None,
                |tid, _table_lock, save_owner| {
                    assert!(save_owner);
                    assert!(registry.all().iter().any(|table| table == tid));
                    assert!(registry.whereis(name).is_none());
                    Ok(())
                },
            )
            .unwrap();
        assert!(registry.whereis(name).is_some_and(|found| found == tid));
    }

    #[test]
    fn duplicate_named_table_cleanup_unlinks_by_table_after_tid_clear() {
        let _registration = arinsal_difftest::register_ets_test_thread();
        let name = global_atoms().intern("registry_duplicate_cleanup").unwrap();
        let owner = Term::small(7).unwrap();
        let mut options = options();
        options.owner = owner;
        options.named_table = true;
        options.name = name;
        let registry = Registry::new();
        let mut head = None;
        let first = registry
            .db
            .create_inner(
                &registry.tables,
                &mut EtsAllCursor::default(),
                options,
                None,
                |_, table, save| {
                    if save {
                        Db::save_owned_table(&mut head, table)
                    } else {
                        Db::delete_owned_table(&mut head, table)
                    }
                },
            )
            .unwrap();

        assert!(matches!(
            registry.db.create_inner(
                &registry.tables,
                &mut EtsAllCursor::default(),
                options,
                None,
                |_, table, save| {
                    if save {
                        Db::save_owned_table(&mut head, table)
                    } else {
                        Db::delete_owned_table(&mut head, table)
                    }
                }
            ),
            Err(EtsError::NameTaken)
        ));
        assert_eq!(head.as_ref().map(OwnedTable::tid), Some(first.clone()));
        assert_eq!(registry.owned_by(head), [first]);
    }

    #[test]
    fn owned_tables_are_visited_oldest_first() {
        let _registration = arinsal_difftest::register_ets_test_thread();
        let owner = Term::small(7).unwrap();
        let mut registry = Registry::new();
        let mut head: Option<OwnedTable> = None;
        let first = registry
            .create(TableOptions { owner, ..options() })
            .unwrap();
        first
            .with_table_lock(|table| Db::save_owned_table(&mut head, table))
            .unwrap()
            .unwrap();
        let second = registry
            .create(TableOptions { owner, ..options() })
            .unwrap();
        second
            .with_table_lock(|table| Db::save_owned_table(&mut head, table))
            .unwrap()
            .unwrap();

        assert_eq!(head.as_ref().map(OwnedTable::tid), Some(first.clone()));
        assert_eq!(
            registry.owned_by(head.clone()),
            [first.clone(), second.clone()]
        );

        first
            .with_table_lock(|table| Db::delete_owned_table(&mut head, table))
            .unwrap()
            .unwrap();
        registry.detach(&first).unwrap();
        assert_eq!(head.as_ref().map(OwnedTable::tid), Some(second.clone()));
        assert_eq!(
            registry.owned_by(head.clone()).as_slice(),
            std::slice::from_ref(&second)
        );
        second
            .with_table_lock(|table| Db::delete_owned_table(&mut head, table))
            .unwrap()
            .unwrap();
        assert!(head.is_none());
    }

    #[test]
    fn detached_table_stays_owned_until_free_table_continue_finishes() {
        let _registration = arinsal_difftest::register_ets_test_thread();
        let owner = Term::small(7).unwrap();
        let mut registry = Registry::new();
        let mut head: Option<OwnedTable> = None;
        let tid = registry
            .create(TableOptions { owner, ..options() })
            .unwrap();
        tid.with_table_lock(|table| Db::save_owned_table(&mut head, table))
            .unwrap()
            .unwrap();
        let table_address = tid.address();
        assert_eq!(head.as_ref().unwrap().address(), table_address);

        let (mut garbage, _, _, deleting) = registry.detach(&tid).unwrap();
        assert_eq!(tid.address(), 0);
        assert_eq!(head.as_ref().unwrap().address(), table_address);
        assert!(head.as_ref().is_some_and(|table| table.tid() == tid));
        assert!(registry.owned_by(head.clone()) == [tid.clone()]);
        let mut reds = isize::MAX;
        assert!(garbage.step(&mut reds));

        Db::delete_deleting_table(&mut head, &deleting).unwrap();
        assert!(head.is_none());
    }

    #[test]
    fn named_bucket_collisions_survive_rename_and_delete() {
        let _registration = arinsal_difftest::register_ets_test_thread();
        use raw::META_NAME_TAB_BUCKET_COUNT;

        let mut registry = Registry::new();
        let first_name = Atom(0x1234);
        let second_name = Atom(0x1234 + META_NAME_TAB_BUCKET_COUNT as u32);
        let renamed_name = Atom(0x1234 + 2 * META_NAME_TAB_BUCKET_COUNT as u32);
        let mut first_options = options();
        first_options.named_table = true;
        first_options.name = first_name;
        let mut second_options = first_options;
        second_options.name = second_name;

        let first = registry.create(first_options).unwrap();
        let second = registry.create(second_options).unwrap();
        assert!(
            registry
                .whereis(first_name)
                .is_some_and(|found| found == first)
        );
        assert!(
            registry
                .whereis(second_name)
                .is_some_and(|found| found == second)
        );

        registry.rename(&first, renamed_name).unwrap();
        assert!(registry.whereis(first_name).is_none());
        assert!(
            registry
                .whereis(renamed_name)
                .is_some_and(|found| found == first)
        );
        assert!(
            registry
                .whereis(second_name)
                .is_some_and(|found| found == second)
        );

        registry.delete(&first).unwrap();
        assert!(registry.whereis(renamed_name).is_none());
        assert!(registry.whereis(second_name).is_some());
    }

    /// The last unfix purges the buckets that `fixdel` names and no others
    /// (db_unfix_table_hash): deleting under a fixation leaves pseudo-deleted nodes, which
    /// stay until the fixation ends.
    #[test]
    fn unfix_purges_the_pseudo_deleted_nodes_of_fixdel_buckets() {
        let _registration = arinsal_difftest::register_ets_test_thread();
        let pid = Term::pid(3, 0).unwrap();
        let mut registry = Registry::new();
        let tid = registry
            .create(TableOptions {
                owner: pid,
                ..options()
            })
            .unwrap();
        let mut table = registry.get_mut(&tid).unwrap();
        let mut heap = VecHeap::new();
        for key in 1..=100 {
            let object = TermBuilder::new(&mut heap)
                .tuple(&[Term::small(key).unwrap(), Term::small(key).unwrap()])
                .unwrap();
            table.insert(&[object]).unwrap();
        }
        let nodes = |table: &Table| {
            let Storage::Hash(storage) = &table.storage else {
                unreachable!("a set is a hash table");
            };
            let mut count = 0;
            for slot in 0..storage.nactive() {
                storage
                    .try_with_slot_ordered(slot, true, |_, _| {
                        count += 1;
                        Ok::<_, EtsError>(())
                    })
                    .unwrap();
            }
            count
        };
        let mut process = raw::ProcessFixations::new();
        let times = fixation_test_times(&mut heap);
        table
            .safe_fixtable_for_at(pid, true, times.0, times.1, &mut process)
            .unwrap();
        for key in 1..=40 {
            table.delete_key(Term::small(key).unwrap());
        }
        assert_eq!(table.len(), 60);
        assert_eq!(nodes(&table), 100, "pseudo-deleted nodes stay while fixed");
        let times = fixation_test_times(&mut heap);
        table
            .safe_fixtable_for_at(pid, false, times.0, times.1, &mut process)
            .unwrap();
        assert_eq!(nodes(&table), 60, "the unfix purges them");
        let times = fixation_test_times(&mut heap);
        table
            .safe_fixtable_for_at(pid, true, times.0, times.1, &mut process)
            .unwrap();
        let times = fixation_test_times(&mut heap);
        table
            .safe_fixtable_for_at(pid, false, times.0, times.1, &mut process)
            .unwrap();
        assert_eq!(nodes(&table), 60);
    }

    fn fixation_test_times(heap: &mut VecHeap) -> (Term, Term) {
        let system = TermBuilder::new(heap)
            .tuple(&[
                Term::small(0).unwrap(),
                Term::small(0).unwrap(),
                Term::small(0).unwrap(),
            ])
            .unwrap();
        (system, Term::small(0).unwrap())
    }
}

#[cfg(test)]
mod stored_size_tests {
    use super::*;

    /// A compressed object without compressed elements is copied out with the size of its
    /// stored tuple. A zero size under-reserves the destination heap and the copy overruns it.
    #[test]
    fn compressed_object_copy_out_reserves_stored_size() {
        let _registration = arinsal_difftest::register_ets_test_thread();
        let mut source = VecHeap::new();
        let object = TermBuilder::new(&mut source)
            .tuple(&[
                Term::small(0).unwrap(),
                Term::small(7).unwrap(),
                Term::small(1).unwrap(),
            ])
            .unwrap();
        let stored = StoredTerm::copy_for_table::<()>(object, true, 2, 1).unwrap();
        let mut out = VecHeap::new();
        let copy = stored.copy_out(&mut out).unwrap();
        assert_eq!(out.used_words(), arinsal_term::size_object(copy));
    }

    /// A source term may point into the DbTerm being overwritten. Keep that block readable until
    /// the replacement has been fully copied, as `db_finalize_resize` does.
    #[test]
    fn overwrite_from_input_reads_its_own_block() {
        let _registration = arinsal_difftest::register_ets_test_thread();
        let mut source = VecHeap::new();
        let list = {
            let mut builder = TermBuilder::new(&mut source);
            let items: Vec<Term> = (0..40).map(|i| Term::small(i).unwrap()).collect();
            builder.list_from_slice(&items).unwrap()
        };
        let object = TermBuilder::new(&mut source)
            .tuple(&[Term::small(1).unwrap(), list])
            .unwrap();
        let mut stored = StoredTerm::copy_for_table::<()>(object, false, 1, 1).unwrap();
        let expected = arinsal_term::size_object(object);
        let own = stored.term();
        let replacement = StoredTerm::copy_for_table(own, false, 1, 1).unwrap();
        stored.replace_row(replacement);
        let mut out = VecHeap::new();
        let copy = stored.copy_out(&mut out).unwrap();
        assert_eq!(arinsal_term::size_object(copy), expected);
        assert!(arinsal_term::exact_eq(copy, object));
    }

    /// `copy_shallow` of a stored block equals the structural copy for every term kind,
    /// including those whose owners it links into the destination (reference-counted binaries).
    #[test]
    fn shallow_copy_out_matches_structural_copy() {
        let _registration = arinsal_difftest::register_ets_test_thread();
        use arinsal_term::{ExportEntry, FunEntry};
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
            let stored = StoredTerm::copy_for_table::<()>(object, false, 1, 1).unwrap();
            assert_eq!(stored.shallow(), shallow, "{name}: shallow flag");
            let mut out = VecHeap::new();
            let copy = stored.copy_out(&mut out).unwrap();
            assert_eq!(
                arinsal_term::to_owned(copy).unwrap(),
                arinsal_term::to_owned(object).unwrap(),
                "{name}"
            );
            assert!(exact_eq(copy, object), "{name}: exact equality");
            if shallow {
                let mut reserved = VecHeap::new();
                stored.copy_out(&mut reserved).unwrap();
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
        let _registration = arinsal_difftest::register_ets_test_thread();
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

        let mut heap = VecHeap::new();
        let pair = TermBuilder::new(&mut heap)
            .tuple(&[Term::small(1).unwrap(), Term::small(2).unwrap()])
            .unwrap();
        let before = arinsal_alloc::typed::ets_allocation_bytes();
        let hash_row = StoredTerm::copy_for_table::<HashPrefix>(pair, false, 1, 2).unwrap();
        let after_hash = arinsal_alloc::typed::ets_allocation_bytes();
        similar_asserts::assert_eq!(after_hash - before, 64);
        let tree_row = StoredTerm::copy_for_table::<TreePrefix>(pair, false, 1, 3).unwrap();
        let after_tree = arinsal_alloc::typed::ets_allocation_bytes();
        similar_asserts::assert_eq!(after_tree - after_hash, 72);
        drop((hash_row, tree_row));
        similar_asserts::assert_eq!(arinsal_alloc::typed::ets_allocation_bytes(), before);
    }
}
