//! Port of erts/emulator/beam/erl_db.c (db_init_lock, db_lock, db_unlock, free_dbtable).

use super::super::{
    DbTable, DbTableCommon, Storage, StorageMut, db_lock_free, ets_rwmtx_spin_count,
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
    pub(in crate::db) fn db_table(&self) -> &'a DbTable {
        self.table
    }

    #[inline]
    pub(in crate::db) fn storage(&self) -> Storage<'_> {
        // SAFETY: this guard holds the table lock for reading or writing, and a table whose
        // backend was released is never locked by a guard that reaches its storage.
        unsafe { self.table.storage_locked() }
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
    pub(in crate::db) fn unlock_and_write(self) -> TableWriteGuard<'a> {
        let table = self.table;
        self.unlock();
        table.write()
    }
}

impl<'a> TableWriteGuard<'a> {
    #[inline]
    pub(in crate::db) fn storage_mut(&mut self) -> StorageMut<'_> {
        // SAFETY: the exclusive guard is the only access to the backend member, and `&mut self`
        // keeps every `storage` view of this guard dead while the result lives.
        unsafe { self.table.table.storage_mut_locked() }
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
