//! Port of erts/emulator/beam/erl_db.h (union db_table) and erl_db.c (schedule_free_dbtable),
//! OTP-29.1.1: the backend members that follow `DbTableCommon` in one table allocation.

use super::super::{
    CATree, DB_CA_ORDERED_SET, DB_ORDERED_SET, DbCreate, DbTable, DbTableCommon, HashStorage,
    Storage, StorageMut, TreeRoot,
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
        create: &DbCreate,
    ) {
        let suffix = slot.write(Self {
            hash: ManuallyDrop::new(DbTableHash {
                lock_array_resize_state: AtomicUsize::new(super::hash_table::RESIZE_NORMAL),
                storage: HashStorage::new(),
            }),
        });
        // SAFETY: the hash member was written just above.
        let hash = unsafe { &mut suffix.hash };
        hash.storage.db_create_hash(
            &common.counters,
            create.write_concurrency,
            create.read_concurrency,
        );
    }

    /// `db_tree.db_create`.
    // Port of erts/emulator/beam/erl_db_tree.c (db_create_tree), OTP-29.1.1.
    pub(in crate::db) fn db_create_tree(
        slot: &mut MaybeUninit<Self>,
        common: &DbTableCommon,
        _create: &DbCreate,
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
        create: &DbCreate,
    ) {
        slot.write(Self {
            catree: ManuallyDrop::new(CATree::new(
                common.keypos as usize,
                create.read_concurrency,
                &common.counters,
            )),
        });
    }
}

impl DbTable {
    fn suffix_ptr(&self) -> *mut DbTableSuffix {
        self.suffix.get()
    }

    /// `&tb->hash` of a hash table, for the lock-free `lock_array_resize_state` read.
    pub(in crate::db) fn hash_suffix(&self) -> Option<&DbTableHash> {
        if self.common().r#type & (DB_ORDERED_SET | DB_CA_ORDERED_SET) != 0 {
            return None;
        }
        // SAFETY: `common.type` says the hash member is live. Only its atomic word is shared
        // without the table lock; the storage after it is reached through the lock guards.
        // A reader that loaded the pointer before `tid_clear` may read this word after
        // `schedule_free_dbtable` overlaid `release`, as `DB_HASH_ADAPT_NUMBER_OF_LOCKS` does.
        Some(unsafe { &*std::ptr::addr_of!((*self.suffix_ptr()).hash).cast::<DbTableHash>() })
    }

    /// The live backend member, read under the table lock.
    ///
    /// # Safety
    /// The caller holds the table lock for reading or writing and the backend was not released.
    #[inline]
    pub(in crate::db) unsafe fn storage_locked(&self) -> Storage<'_> {
        let suffix = self.suffix_ptr();
        let r#type = self.common().r#type;
        // SAFETY: `common.type` selects the member initialized by `DbTable::new`; the caller's
        // lock excludes the writer that holds `storage_mut_locked`.
        unsafe {
            if r#type & DB_ORDERED_SET != 0 {
                Storage::Ordered(&*std::ptr::addr_of!((*suffix).tree).cast::<TreeRoot>())
            } else if r#type & DB_CA_ORDERED_SET != 0 {
                Storage::CATree(&*std::ptr::addr_of!((*suffix).catree).cast::<CATree>())
            } else {
                let hash = std::ptr::addr_of!((*suffix).hash).cast::<DbTableHash>();
                Storage::Hash(&*std::ptr::addr_of!((*hash).storage))
            }
        }
    }

    /// The live backend member, written under the exclusive table lock.
    ///
    /// # Safety
    /// The caller holds the table write lock, no other reference into the backend member is
    /// live, and the backend was not released.
    #[inline]
    #[allow(clippy::mut_from_ref)]
    pub(in crate::db) unsafe fn storage_mut_locked(&self) -> StorageMut<'_> {
        let suffix = self.suffix_ptr();
        let r#type = self.common().r#type;
        // SAFETY: as `storage_locked`; the write lock makes this the only access. The hash
        // projection excludes `lock_array_resize_state`, which stays shared.
        unsafe {
            if r#type & DB_ORDERED_SET != 0 {
                StorageMut::Ordered(&mut *std::ptr::addr_of_mut!((*suffix).tree).cast::<TreeRoot>())
            } else if r#type & DB_CA_ORDERED_SET != 0 {
                StorageMut::CATree(&mut *std::ptr::addr_of_mut!((*suffix).catree).cast::<CATree>())
            } else {
                let hash = std::ptr::addr_of_mut!((*suffix).hash).cast::<DbTableHash>();
                StorageMut::Hash(&mut *std::ptr::addr_of_mut!((*hash).storage))
            }
        }
    }

    /// Drop the backend member and overlay `release.data` on it. Only the common prefix stays
    /// accessible afterwards.
    // Port of erts/emulator/beam/erl_db.c (schedule_free_dbtable: &tb->release.data), OTP-29.1.1.
    pub(in crate::db) fn release_suffix(&self) -> *mut ErtsThrPrgrLaterOp {
        let suffix = self.suffix_ptr();
        let r#type = self.common().r#type;
        let counters = &self.common().counters;
        // SAFETY: the refc reached zero: no guard or deletion uses the backend any more, and
        // readers that may still hold the pointer access only the common prefix. The member
        // selected by `common.type` is live, freed and dropped once here.
        unsafe {
            if r#type & DB_ORDERED_SET != 0 {
                (*std::ptr::addr_of_mut!((*suffix).tree).cast::<TreeRoot>()).free_suffix(counters);
                ManuallyDrop::drop(&mut (*suffix).tree);
            } else if r#type & DB_CA_ORDERED_SET != 0 {
                (*std::ptr::addr_of_mut!((*suffix).catree).cast::<CATree>()).free_suffix(counters);
                ManuallyDrop::drop(&mut (*suffix).catree);
            } else {
                let hash = std::ptr::addr_of_mut!((*suffix).hash).cast::<DbTableHash>();
                (*hash).storage.free_suffix(counters);
                std::ptr::drop_in_place(std::ptr::addr_of_mut!((*hash).storage));
            }
            let release = std::ptr::addr_of_mut!((*suffix).release).cast::<ErtsThrPrgrLaterOp>();
            release.write(ErtsThrPrgrLaterOp::new());
            release
        }
    }
}
