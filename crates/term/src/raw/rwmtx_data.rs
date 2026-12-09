//! A frequent-read `erts_rwmtx_t` together with the table it guards.
// Port of erts/emulator/beam/atom.c (atom_table_lock), erl_node_tables.c (erts_node_table_rwmtx)
// and erl_code_staged.h (`<prefix>_staging_lock`): each is an `erts_rwmtx_t` created with
// `ERTS_RWMTX_TYPE_FREQUENT_READ` and `ERTS_RWMTX_LONG_LIVED` next to the data it protects,
// OTP-29.1.1.

use arinsal_alloc::ethread::{
    ErtsRwMtx, EthrRwMutexLived, EthrRwMutexOptions, EthrRwMutexReadGuard, EthrRwMutexType,
    EthrRwMutexWriteGuard,
};
use std::cell::UnsafeCell;
use std::ops::{Deref, DerefMut};
use std::pin::Pin;

/// An `erts_rwmtx_t` and the data it guards; rust ties the two by type where C keeps two statics.
pub struct RwMtxData<T> {
    rwmtx: ErtsRwMtx,
    data: UnsafeCell<T>,
}

// SAFETY: `data` is reached only through the guards, which hold `rwmtx` shared (read-only access)
// or exclusive (read-write access), or through `data_ptr` whose caller owns the exclusion.
unsafe impl<T: Send + Sync> Sync for RwMtxData<T> {}

/// `erts_rwmtx_rlock` held; dropping it is `erts_rwmtx_runlock`.
#[must_use]
pub struct RwMtxReadGuard<'a, T> {
    data: &'a UnsafeCell<T>,
    _guard: EthrRwMutexReadGuard<'a>,
}

/// `erts_rwmtx_rwlock` held; dropping it is `erts_rwmtx_rwunlock`.
#[must_use]
pub struct RwMtxWriteGuard<'a, T> {
    data: &'a UnsafeCell<T>,
    _guard: EthrRwMutexWriteGuard<'a>,
}

impl<T> RwMtxData<T> {
    /// `erts_rwmtx_init_opt` with `ERTS_RWMTX_TYPE_FREQUENT_READ` and `ERTS_RWMTX_LONG_LIVED`.
    ///
    /// The value must reach its final address (a static) before the first lock, as the C lock
    /// is a static.
    pub fn new(value: T) -> Self {
        Self {
            rwmtx: ErtsRwMtx::with_options(EthrRwMutexOptions {
                kind: EthrRwMutexType::FrequentRead,
                lived: EthrRwMutexLived::Long,
                ..Default::default()
            }),
            data: UnsafeCell::new(value),
        }
    }

    fn rwmtx(&self) -> Pin<&ErtsRwMtx> {
        // SAFETY: every owner of a `RwMtxData` (the atom table, the node table, the staged
        // tables) lives in a static and is never moved once it is reachable by a locker; the lock
        // is not used before that.
        unsafe { Pin::new_unchecked(&self.rwmtx) }
    }

    /// `erts_rwmtx_rlock`.
    pub fn read(&self) -> RwMtxReadGuard<'_, T> {
        RwMtxReadGuard {
            _guard: self.rwmtx().read(),
            data: &self.data,
        }
    }

    /// `erts_rwmtx_rwlock`.
    pub fn write(&self) -> RwMtxWriteGuard<'_, T> {
        RwMtxWriteGuard {
            _guard: self.rwmtx().write(),
            data: &self.data,
        }
    }

    /// The guarded value of a lock nobody can hold yet, as C touches the table of a lock it
    /// has only initialized.
    pub fn get_mut(&mut self) -> &mut T {
        self.data.get_mut()
    }

    /// The guarded value's address, for a reader that may not take the lock: a crash dump reads
    /// tables unlocked (`!ERTS_IS_CRASH_DUMPING`) while every other thread is suspended.
    pub fn data_ptr(&self) -> *mut T {
        self.data.get()
    }
}

impl<T> Deref for RwMtxReadGuard<'_, T> {
    type Target = T;

    fn deref(&self) -> &T {
        // SAFETY: `_guard` holds the rwmtx shared; no writer runs.
        unsafe { &*self.data.get() }
    }
}

impl<T> Deref for RwMtxWriteGuard<'_, T> {
    type Target = T;

    fn deref(&self) -> &T {
        // SAFETY: `_guard` holds the rwmtx exclusively.
        unsafe { &*self.data.get() }
    }
}

impl<T> DerefMut for RwMtxWriteGuard<'_, T> {
    fn deref_mut(&mut self) -> &mut T {
        // SAFETY: as for `deref`; `&mut self` makes this the only reference.
        unsafe { &mut *self.data.get() }
    }
}
