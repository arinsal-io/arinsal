//! Port of erts/emulator/beam/erl_db.c (db_init_lock, db_lock, db_unlock, free_dbtable).

use super::super::{
    CATree, DbTable, DbTableCommon, HashStorage, TreeRoot, db_lock_free, ets_rwmtx_spin_count,
};
use arinsal_alloc::ethread::raw::{
    erts_rwmtx_rlock, erts_rwmtx_runlock, erts_rwmtx_rwlock, erts_rwmtx_rwunlock,
};
use arinsal_alloc::ethread::{ErtsRwMtx, EthrRwMutexOptions, EthrRwMutexType};
use std::marker::PhantomData;
use std::mem::{ManuallyDrop, MaybeUninit};
use std::pin::Pin;

/// Shared access under `db_lock(tb, LCK_READ)`.
pub struct TableReadGuard<'a> {
    table: &'a DbTable,
    on_locking_thread: PhantomData<*mut ()>,
}

/// Exclusive access under `db_lock(tb, LCK_WRITE)`.
pub struct TableWriteGuard<'a> {
    table: ManuallyDrop<TableReadGuard<'a>>,
}

// SAFETY: the table lock protects the mutable part of the table allocation. At one normal
// scheduler, accesses are serialized by that scheduler.
unsafe impl Sync for DbTable {}

pub(in crate::db) fn db_init_rwlock(frequent_read: bool) -> MaybeUninit<ErtsRwMtx> {
    if db_lock_free() {
        return MaybeUninit::uninit();
    }
    let mut options = EthrRwMutexOptions::default();
    if frequent_read {
        options.kind = EthrRwMutexType::FrequentRead;
    }
    options.main_spincount = ets_rwmtx_spin_count();
    MaybeUninit::new(ErtsRwMtx::with_options(options))
}

impl DbTableCommon {
    pub(in crate::db) fn reader_array_size(&self) -> usize {
        if db_lock_free() {
            return 0;
        }
        // SAFETY: the table mutex was initialized for this scheduler count.
        unsafe { self.rwlock.assume_init_ref() }.reader_array_size()
    }

    fn rwlock(&self) -> Option<Pin<&ErtsRwMtx>> {
        if db_lock_free() {
            return None;
        }
        // SAFETY: the lock is initialized and the surrounding published table never moves.
        Some(unsafe { Pin::new_unchecked(self.rwlock.assume_init_ref()) })
    }

    pub(in crate::db) fn destroy_rwlock(&mut self) {
        if !db_lock_free() {
            // SAFETY: the last table reference and thread-progress grace period have passed.
            unsafe { self.rwlock.assume_init_drop() };
        }
    }
}

impl DbTable {
    /// Take the shared table lock in the calling thread's reader group.
    #[inline]
    pub fn read(&self) -> TableReadGuard<'_> {
        if let Some(lock) = self.common().rwlock() {
            // SAFETY: the guard releases this acquisition before its borrow ends.
            unsafe { erts_rwmtx_rlock(lock) };
        }
        TableReadGuard {
            table: self,
            on_locking_thread: PhantomData,
        }
    }

    /// The table as `print_table` reads it: without `db_lock`, while every managed thread is
    /// blocked (`erts_db_foreach_table` asserts `erts_thr_progress_is_blocking()`). The view
    /// is never dropped, so no unlock follows.
    // Port of erts/emulator/beam/erl_db.c (db_info_print, print_table), OTP-29.1.1.
    pub(in crate::db) fn with_blocked_view<R>(
        &self,
        f: impl FnOnce(&TableReadGuard<'_>) -> R,
    ) -> R {
        let view = ManuallyDrop::new(TableReadGuard {
            table: self,
            on_locking_thread: PhantomData,
        });
        f(&view)
    }

    /// Exclusive backend access before publication or after `DB_DELETE` revokes access.
    // Port of erts/emulator/beam/erl_db.c (ets_new_2, free_table_continue), OTP-29.1.1.
    pub(in crate::db) fn with_exclusive_access<R>(
        &self,
        f: impl FnOnce(&mut TableWriteGuard<'_>) -> R,
    ) -> R {
        let mut view = ManuallyDrop::new(TableWriteGuard {
            table: ManuallyDrop::new(TableReadGuard {
                table: self,
                on_locking_thread: PhantomData,
            }),
        });
        f(&mut view)
    }

    /// Take the exclusive table lock.
    #[inline]
    pub fn write(&self) -> TableWriteGuard<'_> {
        if let Some(lock) = self.common().rwlock() {
            // SAFETY: the guard releases this acquisition before its borrow ends.
            unsafe { erts_rwmtx_rwlock(lock) };
            if self.is_fine_locked() {
                self.common().is_thread_safe.set(true);
            }
        }
        TableWriteGuard {
            table: ManuallyDrop::new(TableReadGuard {
                table: self,
                on_locking_thread: PhantomData,
            }),
        }
    }
}

impl<'a> TableReadGuard<'a> {
    /// `tb`: the locked `DbTable *`.
    pub fn db_table(&self) -> &'a DbTable {
        self.table
    }

    /// `&tb->hash` of a `db_hash` table.
    #[inline(always)]
    pub(in crate::db) fn hash(&self) -> &HashStorage {
        assert!(self.table.is_hash_table(), "db_hash method on a hash table");
        // SAFETY: this guard holds the table lock for reading or writing, which excludes the
        // writer of `hash_mut`; `common.type` selects the hash member, and a table whose backend
        // was released is never locked by a guard.
        unsafe { &*self.table.hash_ptr() }
    }

    /// `&tb->tree` of a `db_tree` table.
    #[inline(always)]
    pub(in crate::db) fn tree(&self) -> &TreeRoot {
        assert!(self.table.is_tree_table(), "db_tree method on a tree table");
        // SAFETY: as `hash`.
        unsafe { &*self.table.tree_ptr() }
    }

    /// `&tb->catree` of a `db_catree` table.
    #[inline(always)]
    pub(in crate::db) fn catree(&self) -> &CATree {
        assert!(
            self.table.is_catree_table(),
            "db_catree method on a CA tree table"
        );
        // SAFETY: as `hash`; the CA tree is never borrowed mutably under a shared table lock.
        unsafe { &*self.table.catree_ptr() }
    }

    pub(in crate::db) fn heir_data(&self) -> &crate::db::dbterm::HeirData {
        // SAFETY: only a table write guard can replace common.heir_data.
        unsafe { &*self.common().heir_data.as_ptr() }
    }

    /// The common prefix of the locked table.
    #[inline(always)]
    pub fn common(&self) -> &'a DbTableCommon {
        self.table.common()
    }

    /// Release the table read lock at `db_unlock`.
    #[inline(always)]
    pub fn unlock(self) {
        ManuallyDrop::new(self).runlock();
    }

    #[inline(always)]
    fn runlock(&self) {
        if let Some(lock) = self.common().rwlock() {
            // SAFETY: this guard holds the read acquisition on the current thread.
            unsafe { erts_rwmtx_runlock(lock) };
        }
    }

    // Port of erts/emulator/beam/erl_db.c (unfix_table_locked), OTP-29.1.1.
    pub(crate) fn unlock_and_write(self) -> TableWriteGuard<'a> {
        let table = self.table;
        self.unlock();
        table.write()
    }
}

impl<'a> TableWriteGuard<'a> {
    /// `&tb->hash` of a `db_hash` table under the exclusive table lock.
    #[inline(always)]
    pub(in crate::db) fn hash_mut(&mut self) -> &mut HashStorage {
        assert!(
            self.db_table().is_hash_table(),
            "db_hash method on a hash table"
        );
        // SAFETY: the write lock or the table's lifecycle excludes every other guard, and
        // `&mut self` every shared view of this one while the result lives. A lookup without a
        // lock still loads atomics of the hash member (`hash_shared`): it is not `Unpin`, so
        // `&mut` to it does not claim that nobody else does.
        unsafe { &mut *self.table.table.hash_ptr() }
    }

    /// `&tb->tree` of a `db_tree` table under the exclusive table lock.
    #[inline(always)]
    pub(in crate::db) fn tree_mut(&mut self) -> &mut TreeRoot {
        assert!(
            self.db_table().is_tree_table(),
            "db_tree method on a tree table"
        );
        // SAFETY: as `hash_mut`; every user of a tree holds a guard.
        unsafe { &mut *self.table.table.tree_ptr() }
    }

    /// `&tb->catree` of a `db_catree` table under the exclusive table lock.
    #[inline(always)]
    pub(in crate::db) fn catree_mut(&mut self) -> &mut CATree {
        assert!(
            self.db_table().is_catree_table(),
            "db_catree method on a CA tree table"
        );
        // SAFETY: as `tree_mut`.
        unsafe { &mut *self.table.table.catree_ptr() }
    }

    /// Release the table write lock at `db_unlock`.
    #[inline(always)]
    pub fn unlock(self) {
        ManuallyDrop::new(self).rwunlock();
    }

    #[inline(always)]
    fn rwunlock(&self) {
        if let Some(lock) = self.common().rwlock() {
            if self.db_table().is_fine_locked() {
                self.common().is_thread_safe.set(false);
            }
            // SAFETY: this guard holds the write acquisition on the current thread.
            unsafe { erts_rwmtx_rwunlock(lock) };
        }
    }
}

impl<'a> std::ops::Deref for TableWriteGuard<'a> {
    type Target = TableReadGuard<'a>;

    #[inline]
    fn deref(&self) -> &Self::Target {
        &self.table
    }
}

impl Drop for TableReadGuard<'_> {
    #[inline]
    fn drop(&mut self) {
        self.runlock();
    }
}

impl Drop for TableWriteGuard<'_> {
    #[inline]
    fn drop(&mut self) {
        self.rwunlock();
    }
}

/// The table locked by `db_lock(tb, kind)`: `Write` when `tb->common.is_thread_safe` (an
/// exclusive `LCK_WRITE`, or `LCK_WRITE_REC` on a table without fine locking), `Read` for
/// `LCK_READ` and for `LCK_WRITE_REC` on a fine-locked table, whose backend locks its own
/// buckets or base nodes.
// Port of erts/emulator/beam/erl_db.c (db_lock, db_is_exclusive), OTP-29.1.1.
pub enum TableGuard<'a> {
    /// A shared `rlock` of `common.rwlock`.
    Read(TableReadGuard<'a>),
    /// The exclusive `rwlock` of `common.rwlock`.
    Write(TableWriteGuard<'a>),
}

impl<'a> std::ops::Deref for TableGuard<'a> {
    type Target = TableReadGuard<'a>;

    fn deref(&self) -> &Self::Target {
        match self {
            Self::Read(table) => table,
            Self::Write(table) => table,
        }
    }
}

impl<'a> TableGuard<'a> {
    /// `tb->common` of the locked table.
    pub fn common(&self) -> &'a DbTableCommon {
        match self {
            Self::Read(table) => table.common(),
            Self::Write(table) => table.common(),
        }
    }

    /// The read guard of a table locked with `LCK_READ`.
    pub fn into_read(self) -> TableReadGuard<'a> {
        match self {
            Self::Read(table) => table,
            Self::Write(_) => panic!("the table is not read-locked"),
        }
    }

    /// The write guard of a table locked with `LCK_WRITE`.
    pub fn into_write(self) -> TableWriteGuard<'a> {
        match self {
            Self::Write(table) => table,
            Self::Read(_) => panic!("the table is not write-locked"),
        }
    }

    pub fn write_guard(&mut self) -> &mut TableWriteGuard<'a> {
        match self {
            Self::Write(table) => table,
            Self::Read(_) => panic!("cannot mutably access a read-locked ETS table"),
        }
    }
}
