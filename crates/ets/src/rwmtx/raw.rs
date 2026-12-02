//! Port of erts/emulator/beam/erl_db.c (db_init_lock, db_lock, db_unlock, free_dbtable).

use super::RwMtx;
use crate::db_lock_free;
use std::cell::UnsafeCell;
use std::mem::MaybeUninit;

/// The erts rwmutex and the value it protects. `TABLE` marks `DbTableCommon.rwlock`,
/// which is present in the layout but uninitialized at one normal scheduler.
#[repr(C)]
pub struct RwMtxLock<T, H = (), const TABLE: bool = false> {
    mtx: MaybeUninit<RwMtx>,
    header: H,
    data: UnsafeCell<T>,
}

// SAFETY: the initialized mutex excludes simultaneous write borrows of `data`. A table with
// no mutex is reachable only from the one normal scheduler (or with schedulers stopped).
// The emulator's table operations finish their borrows before yielding or changing lock kind.
unsafe impl<T: Send + Sync, H: Sync, const TABLE: bool> Sync for RwMtxLock<T, H, TABLE> {}

/// Shared access.
pub struct RwMtxReadGuard<'a, T, H = (), const TABLE: bool = false> {
    lock: &'a RwMtxLock<T, H, TABLE>,
    group: usize,
}

/// Exclusive access.
pub struct RwMtxWriteGuard<'a, T, H = (), const TABLE: bool = false> {
    lock: &'a RwMtxLock<T, H, TABLE>,
}

impl<T> RwMtxLock<T> {
    /// Create an unlocked lock of the normal type around `value`.
    pub fn new(value: T) -> Self {
        Self::with_header(value, (), false)
    }

    /// Create an unlocked frequent-read lock around `value`.
    pub fn new_freq_read(value: T) -> Self {
        Self::with_header(value, (), true)
    }
}

impl<T, H, const TABLE: bool> RwMtxLock<T, H, TABLE> {
    pub(crate) fn with_header(value: T, header: H, frequent_read: bool) -> Self {
        let mtx = if TABLE && db_lock_free() {
            MaybeUninit::uninit()
        } else if frequent_read {
            MaybeUninit::new(RwMtx::new_freq_read())
        } else {
            MaybeUninit::new(RwMtx::new())
        };
        Self {
            mtx,
            header,
            data: UnsafeCell::new(value),
        }
    }

    #[inline(always)]
    pub(super) fn mutex(&self) -> Option<&RwMtx> {
        if TABLE && db_lock_free() {
            return None;
        }
        // SAFETY: the scheduler count is fixed before creating a table. The other rwmutexes
        // are always initialized by their constructor.
        Some(unsafe { self.mtx.assume_init_ref() })
    }

    pub(crate) fn header(&self) -> &H {
        &self.header
    }

    /// Access the value of a lock nobody else holds.
    pub fn get_mut(&mut self) -> &mut T {
        self.data.get_mut()
    }

    /// Lock for reading as the calling thread's reader group.
    pub fn read(&self) -> RwMtxReadGuard<'_, T, H, TABLE> {
        let group = self.mutex().map_or(0, |mtx| {
            let group = mtx.calling_reader_group();
            mtx.read_lock(group);
            group
        });
        RwMtxReadGuard { lock: self, group }
    }

    /// Lock for reading in reader group `group`, the scheduler id of the caller.
    #[inline]
    pub fn read_at(&self, group: usize) -> RwMtxReadGuard<'_, T, H, TABLE> {
        if let Some(mtx) = self.mutex() {
            mtx.read_lock(group);
        }
        RwMtxReadGuard { lock: self, group }
    }

    /// Try to lock for reading in reader group `group` (`ethr_rwmutex_tryrlock`).
    pub fn try_read_at(&self, group: usize) -> Option<RwMtxReadGuard<'_, T, H, TABLE>> {
        self.mutex()
            .is_none_or(|mtx| mtx.try_read_lock(group))
            .then(|| RwMtxReadGuard { lock: self, group })
    }

    /// Lock for writing (`ethr_rwmutex_rwlock`).
    #[inline]
    pub fn write(&self) -> RwMtxWriteGuard<'_, T, H, TABLE> {
        if let Some(mtx) = self.mutex() {
            mtx.write_lock();
        }
        RwMtxWriteGuard { lock: self }
    }

    /// Try to lock for writing (`ethr_rwmutex_tryrwlock`).
    pub fn try_write(&self) -> Option<RwMtxWriteGuard<'_, T, H, TABLE>> {
        self.mutex()
            .is_none_or(RwMtx::try_write_lock)
            .then(|| RwMtxWriteGuard { lock: self })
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
        if let Some(mtx) = self.lock.mutex() {
            mtx.read_unlock(self.group);
        }
    }
}

impl<'a, T, H, const TABLE: bool> RwMtxReadGuard<'a, T, H, TABLE> {
    pub(crate) fn header(&self) -> &'a H {
        self.lock.header()
    }

    // Port of erts/emulator/beam/erl_db.c (unfix_table_locked), OTP-29.1.1.
    pub(crate) fn unlock_and_write(self) -> RwMtxWriteGuard<'a, T, H, TABLE> {
        let lock = self.lock;
        drop(self);
        lock.write()
    }
}

impl<'a, T, H, const TABLE: bool> RwMtxWriteGuard<'a, T, H, TABLE> {
    pub(crate) fn header(&self) -> &'a H {
        self.lock.header()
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
        if let Some(mtx) = self.lock.mutex() {
            mtx.write_unlock();
        }
    }
}
