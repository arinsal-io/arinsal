//! Port of erts/emulator/beam/erl_db.h (union db_table) and erl_db.c (schedule_free_dbtable),
//! OTP-29.1.1: the backend members that follow `DbTableCommon` in one table allocation.

use super::super::{
    CATree, DB_CA_ORDERED_SET, DB_FINE_LOCKED_AUTO, DB_ORDERED_SET, DbTable, DbTableCommon,
    HashStorage, TreeRoot,
};
use arinsal_thr_progress::ErtsThrPrgrLaterOp;
use std::mem::{ManuallyDrop, MaybeUninit};
use std::sync::atomic::AtomicUsize;

/// `DbTableHash` after its `common` member.
// Port of erts/emulator/beam/erl_db_hash.h (DbTableHash), OTP-29.1.1.
#[repr(C)]
pub(in crate::db) struct DbTableHash {
    /// `tb->hash.lock_array_resize_state`, read by `DB_HASH_ADAPT_NUMBER_OF_LOCKS` before the
    /// table lock is taken.
    pub(in crate::db) lock_array_resize_state: AtomicUsize,
    storage: HashStorage,
}

/// The members of `union db_table` after `DbTableCommon`; `common.type` selects the live one.
/// `release` overlays the backend once it has released its allocations.
// Port of erts/emulator/beam/erl_db.h (union db_table, DbTableRelease), OTP-29.1.1.
#[repr(C)]
pub(in crate::db) union DbTableSuffix {
    hash: ManuallyDrop<DbTableHash>,
    tree: ManuallyDrop<TreeRoot>,
    catree: ManuallyDrop<CATree>,
    release: ManuallyDrop<ErtsThrPrgrLaterOp>,
}

impl DbTableSuffix {
    /// `db_hash.db_create`: write the hash member into the allocated table and initialize it
    /// there, so `segtab` can point at `first_segtab`.
    // Port of erts/emulator/beam/erl_db_hash.c (db_create_hash), OTP-29.1.1.
    pub(in crate::db) fn db_create_hash(
        slot: &mut MaybeUninit<Self>,
        common: &DbTableCommon,
        number_of_locks: usize,
    ) {
        let suffix = slot.write(Self {
            hash: ManuallyDrop::new(DbTableHash {
                lock_array_resize_state: AtomicUsize::new(super::hash_table::RESIZE_NORMAL),
                storage: HashStorage::new(),
            }),
        });
        // SAFETY: the hash member was written just above.
        let hash = unsafe { &mut suffix.hash };
        hash.storage
            .db_create_hash(&common.counters, common.r#type, number_of_locks);
    }

    /// `db_tree.db_create`.
    // Port of erts/emulator/beam/erl_db_tree.c (db_create_tree), OTP-29.1.1.
    pub(in crate::db) fn db_create_tree(
        slot: &mut MaybeUninit<Self>,
        common: &DbTableCommon,
        _number_of_locks: usize,
    ) {
        slot.write(Self {
            tree: ManuallyDrop::new(TreeRoot::new(&common.counters)),
        });
    }

    /// `db_catree.db_create`.
    // Port of erts/emulator/beam/erl_db_catree.c (db_create_catree), OTP-29.1.1.
    pub(in crate::db) fn db_create_catree(
        slot: &mut MaybeUninit<Self>,
        common: &DbTableCommon,
        _number_of_locks: usize,
    ) {
        slot.write(Self {
            catree: ManuallyDrop::new(CATree::new(common)),
        });
    }
}

impl DbTable {
    fn suffix_ptr(&self) -> *mut DbTableSuffix {
        self.suffix.get()
    }

    /// The hash resize word can be read before acquiring the table lock.
    #[inline(always)]
    pub(in crate::db) fn hash_resize_state(&self) -> Option<&AtomicUsize> {
        (self.common().r#type & (DB_ORDERED_SET | DB_CA_ORDERED_SET | DB_FINE_LOCKED_AUTO)
            == DB_FINE_LOCKED_AUTO)
            .then(|| {
                // SAFETY: this word is initialized for a hash table and remains atomic when
                // enqueue_later_op writes the overlaid release.data.later.
                unsafe { &*self.suffix_ptr().cast::<AtomicUsize>() }
            })
    }

    /// `IS_HASH_TABLE(tb->common.type)`: the `hash` member is the live one.
    #[inline(always)]
    pub(crate) fn is_hash_table(&self) -> bool {
        self.common().r#type & (DB_ORDERED_SET | DB_CA_ORDERED_SET) == 0
    }

    /// `IS_TREE_TABLE(tb->common.type)`.
    #[inline(always)]
    pub(in crate::db) fn is_tree_table(&self) -> bool {
        self.common().r#type & DB_ORDERED_SET != 0
    }

    /// `IS_CATREE_TABLE(tb->common.type)`.
    #[inline(always)]
    pub(in crate::db) fn is_catree_table(&self) -> bool {
        self.common().r#type & DB_CA_ORDERED_SET != 0
    }

    /// `&tb->hash`: the hash member's storage, behind `lock_array_resize_state`. Every union
    /// member starts at the suffix, and `ManuallyDrop` keeps its member's layout.
    #[inline(always)]
    pub(in crate::db) fn hash_ptr(&self) -> *mut HashStorage {
        self.suffix_ptr()
            .cast::<u8>()
            .wrapping_add(std::mem::offset_of!(DbTableHash, storage))
            .cast()
    }

    /// `&tb->hash` of a lookup that holds no lock, which reads only the atomic members.
    #[inline(always)]
    pub(in crate::db) fn hash_shared(&self) -> &HashStorage {
        debug_assert!(self.is_hash_table());
        // SAFETY: the member was written when the table was made, and the table block outlives
        // the thread progress of the caller. `DbTableRelease` does not reach the members that a
        // lookup loads.
        unsafe { &*self.hash_ptr() }
    }

    /// `&tb->tree`.
    #[inline(always)]
    pub(in crate::db) fn tree_ptr(&self) -> *mut TreeRoot {
        self.suffix_ptr().cast()
    }

    /// `&tb->catree`.
    #[inline(always)]
    pub(in crate::db) fn catree_ptr(&self) -> *mut CATree {
        self.suffix_ptr().cast()
    }

    /// `&tb->release.data`: the backend has already released its allocations.
    // Port of erts/emulator/beam/erl_db.c (schedule_free_dbtable), OTP-29.1.1.
    pub(in crate::db) fn release_data(&self) -> *mut ErtsThrPrgrLaterOp {
        // SAFETY: refc is zero, and only the hash's first atomic word can still be read
        // by a lookup in progress. For ordered tables initialize the later-op's atomic.
        unsafe {
            let release = (&raw mut (*self.suffix_ptr()).release).cast::<ErtsThrPrgrLaterOp>();
            if !self.is_hash_table() {
                release.write(ErtsThrPrgrLaterOp::new());
            }
            release
        }
    }
}
