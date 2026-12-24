//! How a table is named and held: Tid, DbTablePtr, NewTable and SharedTable.
//! Port of erts/emulator/beam/erl_db.c, OTP-29.1.1.

use super::TableWriteGuard;
use super::raw;
use super::{DbTable, EtsError, TableOptions};
use arinsal_term::{HeapAlloc, MagicBin, Term, TermBuilder};
use std::ptr::NonNull;

/// A strong handle to a table's magic binary, which is the table identity in erts.
#[derive(Clone)]
pub struct Tid(pub(super) SharedTable);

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
pub struct DbTablePtr(pub(super) NonNull<DbTable>);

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

/// A table identity backed by its nullable magic-binary table pointer.
///
/// Port of erts/emulator/beam/erl_db.c (`tid2tab`, `btid2tab`), OTP-29.1.1.
#[derive(Clone)]
pub(in crate::db) struct SharedTable(pub(super) arinsal_term::MagicBin);

/// The nullable `DbTable *` carried by an ETS tid magic binary.
// Port of erts/emulator/beam/erl_db.c (`make_btid`, `btid2tab`), OTP-29.1.1.
#[repr(transparent)]
pub(in crate::db) struct TableReference {
    pub(super) table: raw::TablePointer,
}

pub(super) fn finalize_table_tid(
    _: &arinsal_term::MagicRef,
    reference: &mut TableReference,
) -> bool {
    // Port of erts/emulator/beam/erl_db.c (`db_table_tid_destructor`): the table pointer must
    // already be NULL when the last reference to the tid binary is released.
    assert!(reference.table.is_null());
    true
}

/// `tb` of `ets_new_2` from its allocation to `save_sched_table`: no other thread can reach
/// the table yet, so `set_heir` writes its fields without `db_lock`, as erts does.
// Port of erts/emulator/beam/erl_db.c (ets_new_2), OTP-29.1.1.
pub struct NewTable(pub(super) DbTablePtr);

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
    pub(super) fn from_magic(magic: MagicBin) -> Self {
        Self(magic)
    }

    pub(super) fn is_live(&self) -> bool {
        self.table_pointer().is_some()
    }

    fn table_address(&self) -> usize {
        self.table_pointer()
            .map_or(0, |table| table.as_ptr() as usize)
    }

    pub(super) fn table_pointer(&self) -> Option<NonNull<DbTable>> {
        self.0
            .downcast_ref::<TableReference>()
            .and_then(|reference| reference.table.pointer())
    }

    pub(super) fn table_ref(&self) -> Option<&DbTable> {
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
