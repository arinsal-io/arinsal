//! Port of erts/emulator/beam/erl_db.c (db_init_lock, db_lock, db_unlock, free_dbtable).

use crate::db::db_lock_free;
use arinsal_alloc::ethread::raw::{
    erts_rwmtx_rlock, erts_rwmtx_runlock, erts_rwmtx_rwlock, erts_rwmtx_rwunlock,
    erts_rwmtx_tryrlock, erts_rwmtx_tryrwlock,
};
use arinsal_alloc::ethread::{ErtsRwMtx, EthrRwMutexOptions, EthrRwMutexType};
use std::cell::UnsafeCell;
use std::marker::PhantomData;
use std::mem::{ManuallyDrop, MaybeUninit};
use std::pin::Pin;

/// The erts rwmutex and the value it protects. `TABLE` marks `DbTableCommon.rwlock`,
/// which is present in the layout but uninitialized at one normal scheduler.
#[repr(C)]
pub struct RwMtxLock<T, H = (), const TABLE: bool = false> {
    mtx: MaybeUninit<ErtsRwMtx>,
    header: H,
    data: UnsafeCell<T>,
}

// SAFETY: the initialized mutex excludes simultaneous write borrows of `data`. A table with
// no mutex is reachable only from the one normal scheduler (or with schedulers stopped).
// The emulator's table operations finish their borrows before yielding or changing lock kind.
unsafe impl<T: Send + Sync, H: Sync, const TABLE: bool> Sync for RwMtxLock<T, H, TABLE> {}

/// Shared access.
pub struct RwMtxReadGuard<'a, T, H = (), const TABLE: bool = false> {
    lock: Pin<&'a RwMtxLock<T, H, TABLE>>,
    on_locking_thread: PhantomData<*mut ()>,
}

/// Exclusive access.
pub struct RwMtxWriteGuard<'a, T, H = (), const TABLE: bool = false> {
    lock: Pin<&'a RwMtxLock<T, H, TABLE>>,
    on_locking_thread: PhantomData<*mut ()>,
}

impl<T, H, const TABLE: bool> RwMtxLock<T, H, TABLE> {
    pub(in crate::db) fn with_header(value: T, header: H, frequent_read: bool) -> Self {
        let mtx = if TABLE && db_lock_free() {
            MaybeUninit::uninit()
        } else {
            let mut options = EthrRwMutexOptions::default();
            if frequent_read {
                options.kind = EthrRwMutexType::FrequentRead;
            }
            options.main_spincount = crate::db::ets_rwmtx_spin_count();
            MaybeUninit::new(ErtsRwMtx::with_options(options))
        };
        Self {
            mtx,
            header,
            data: UnsafeCell::new(value),
        }
    }

    #[inline(always)]
    fn mutex(self: Pin<&Self>) -> Option<Pin<&ErtsRwMtx>> {
        if TABLE && db_lock_free() {
            return None;
        }
        // SAFETY: the constructor initialized this field and its pin is structural.
        Some(unsafe { self.map_unchecked(|lock| lock.mtx.assume_init_ref()) })
    }

    pub(in crate::db) fn header(&self) -> &H {
        &self.header
    }

    /// Allocated bytes in the rwmutex reader array, as `erts_rwmtx_size` reports.
    pub(in crate::db) fn reader_array_size(&self) -> usize {
        if TABLE && db_lock_free() {
            return 0;
        }
        // SAFETY: this constructor initialized the mutex for the fixed scheduler count.
        unsafe { self.mtx.assume_init_ref() }.reader_array_size()
    }

    /// Access the value of a lock nobody else holds.
    pub fn get_mut(&mut self) -> &mut T {
        self.data.get_mut()
    }

    /// Lock for reading as the calling thread's reader group.
    pub fn rlock(self: Pin<&Self>) -> RwMtxReadGuard<'_, T, H, TABLE> {
        if let Some(lock) = self.mutex() {
            // SAFETY: the guard releases the acquired lock before the borrow ends.
            unsafe { erts_rwmtx_rlock(lock) };
        }
        RwMtxReadGuard {
            lock: self,
            on_locking_thread: PhantomData,
        }
    }

    /// Try to lock for reading (`ethr_rwmutex_tryrlock`).
    pub fn try_rlock(self: Pin<&Self>) -> Option<RwMtxReadGuard<'_, T, H, TABLE>> {
        if let Some(lock) = self.mutex() {
            // SAFETY: success is returned as a read guard that owns the lock.
            if !unsafe { erts_rwmtx_tryrlock(lock) } {
                return None;
            }
        }
        Some(RwMtxReadGuard {
            lock: self,
            on_locking_thread: PhantomData,
        })
    }

    /// Lock for writing (`ethr_rwmutex_rwlock`).
    #[inline]
    pub fn rwlock(self: Pin<&Self>) -> RwMtxWriteGuard<'_, T, H, TABLE> {
        if let Some(lock) = self.mutex() {
            // SAFETY: the guard releases the acquired lock before the borrow ends.
            unsafe { erts_rwmtx_rwlock(lock) };
        }
        RwMtxWriteGuard {
            lock: self,
            on_locking_thread: PhantomData,
        }
    }

    /// Try to lock for writing (`ethr_rwmutex_tryrwlock`).
    pub fn try_rwlock(self: Pin<&Self>) -> Option<RwMtxWriteGuard<'_, T, H, TABLE>> {
        if let Some(lock) = self.mutex() {
            // SAFETY: success is returned as a write guard that owns the lock.
            if !unsafe { erts_rwmtx_tryrwlock(lock) } {
                return None;
            }
        }
        Some(RwMtxWriteGuard {
            lock: self,
            on_locking_thread: PhantomData,
        })
    }
}

impl<T, H, const TABLE: bool> Drop for RwMtxLock<T, H, TABLE> {
    fn drop(&mut self) {
        if !TABLE || !db_lock_free() {
            // SAFETY: only entries whose mutex was initialized reach erts_rwmtx_destroy.
            unsafe { self.mtx.assume_init_drop() };
        }
    }
}

impl<T, H, const TABLE: bool> std::ops::Deref for RwMtxReadGuard<'_, T, H, TABLE> {
    type Target = T;

    #[inline]
    fn deref(&self) -> &T {
        // SAFETY: the table is shared only while this borrow excludes a writer, either through
        // the read lock or by executing on the single normal scheduler.
        unsafe { &*self.lock.data.get() }
    }
}

impl<T, H, const TABLE: bool> Drop for RwMtxReadGuard<'_, T, H, TABLE> {
    #[inline]
    fn drop(&mut self) {
        self.runlock();
    }
}

impl<'a, T, H, const TABLE: bool> RwMtxReadGuard<'a, T, H, TABLE> {
    /// Release the table read lock at `db_unlock`.
    // Port of erts/emulator/beam/erl_db.c (db_unlock), OTP-29.1.1.
    #[inline(always)]
    pub fn unlock(self) {
        ManuallyDrop::new(self).runlock();
    }

    #[inline(always)]
    fn runlock(&self) {
        if let Some(lock) = self.lock.mutex() {
            // SAFETY: the acquiring thread still owns the read lock for this guard.
            unsafe { erts_rwmtx_runlock(lock) };
        }
    }

    pub(in crate::db) fn header(&self) -> &'a H {
        self.lock.get_ref().header()
    }

    // Port of erts/emulator/beam/erl_db.c (unfix_table_locked), OTP-29.1.1.
    pub(in crate::db) fn unlock_and_write(self) -> RwMtxWriteGuard<'a, T, H, TABLE> {
        let lock = self.lock;
        self.unlock();
        lock.rwlock()
    }
}

impl<'a, T, H, const TABLE: bool> RwMtxWriteGuard<'a, T, H, TABLE> {
    /// Release the table write lock at `db_unlock`.
    // Port of erts/emulator/beam/erl_db.c (db_unlock), OTP-29.1.1.
    #[inline(always)]
    pub fn unlock(self) {
        ManuallyDrop::new(self).rwunlock();
    }

    #[inline(always)]
    fn rwunlock(&self) {
        if let Some(lock) = self.lock.mutex() {
            // SAFETY: the acquiring thread still owns the write lock for this guard.
            unsafe { erts_rwmtx_rwunlock(lock) };
        }
    }

    pub(in crate::db) fn header(&self) -> &'a H {
        self.lock.get_ref().header()
    }
}

impl<T, H, const TABLE: bool> std::ops::Deref for RwMtxWriteGuard<'_, T, H, TABLE> {
    type Target = T;

    #[inline]
    fn deref(&self) -> &T {
        // SAFETY: the same exclusive access required by DerefMut covers this shared borrow.
        unsafe { &*self.lock.data.get() }
    }
}

impl<T, H, const TABLE: bool> std::ops::DerefMut for RwMtxWriteGuard<'_, T, H, TABLE> {
    #[inline]
    fn deref_mut(&mut self) -> &mut T {
        // SAFETY: the guard holds the write lock or the single normal scheduler has exclusive
        // access until the operation returns.
        unsafe { &mut *self.lock.data.get() }
    }
}

impl<T, H, const TABLE: bool> Drop for RwMtxWriteGuard<'_, T, H, TABLE> {
    #[inline]
    fn drop(&mut self) {
        self.rwunlock();
    }
}
