//! Port of erts/emulator/beam/register.c (reg_alloc, reg_free, regtab_rwmtx), OTP-29.1.1.

use super::{ProcessReg, RegProc};
use arinsal_alloc::ethread::{
    ErtsRwMtx, EthrRwMutexLived, EthrRwMutexOptions, EthrRwMutexReadGuard, EthrRwMutexType,
    EthrRwMutexWriteGuard,
};
use arinsal_alloc::typed::{ErtsAlcType, erts_alloc_enomem, erts_alloc_fnf, erts_free};
use std::cell::UnsafeCell;
use std::ops::{Deref, DerefMut};
use std::pin::Pin;
use std::ptr::NonNull;

/// A `RegProc` hash object, owned by the registry. A process points directly at it until
/// `erts_unregister_name` clears the process field under MAIN and erases the entry.
pub(super) struct RegProcOwner(NonNull<RegProc>);

// SAFETY: the owner frees the allocation under the registry lock and after clearing the
// process's pointer under MAIN. The hash bucket links belong exclusively to the registry.
unsafe impl Send for RegProcOwner {}
// SAFETY: hash readers share the registry lock, which excludes link mutations by writers.
unsafe impl Sync for RegProcOwner {}

impl RegProcOwner {
    pub(super) fn new(entry: RegProc) -> Self {
        let ty = ErtsAlcType::REG_PROC;
        let size = std::mem::size_of::<RegProc>();
        let address = erts_alloc_fnf(ty, size)
            .unwrap_or_else(|_| erts_alloc_enomem(ty, size))
            .cast();
        // SAFETY: the allocator returned aligned storage for this object.
        unsafe { address.write(entry) };
        Self(address)
    }

    pub(super) fn pointer(&self) -> NonNull<RegProc> {
        self.0
    }
}

impl Deref for RegProcOwner {
    type Target = RegProc;

    fn deref(&self) -> &RegProc {
        // SAFETY: the guard covering this entry keeps the allocation live.
        unsafe { self.0.as_ref() }
    }
}

impl Drop for RegProcOwner {
    fn drop(&mut self) {
        // SAFETY: the registry has unlinked this object and owns its allocation.
        unsafe { self.0.drop_in_place() };
        erts_free(ErtsAlcType::REG_PROC, self.0.cast());
    }
}

/// `regtab_rwmtx` and the table it protects, pinned by the runtime allocation.
pub(crate) struct RegisterTable {
    lock: ErtsRwMtx,
    table: UnsafeCell<ProcessReg>,
}

// SAFETY: the native read/write lock governs access to the register table.
unsafe impl Sync for RegisterTable {}

impl RegisterTable {
    pub(crate) fn new() -> Self {
        Self {
            lock: ErtsRwMtx::with_options(EthrRwMutexOptions {
                kind: EthrRwMutexType::FrequentRead,
                lived: EthrRwMutexLived::Long,
                ..EthrRwMutexOptions::default()
            }),
            table: UnsafeCell::new(ProcessReg::new()),
        }
    }

    fn lock(&self) -> Pin<&ErtsRwMtx> {
        // SAFETY: the registry is used only after its runtime has its permanent address.
        unsafe { Pin::new_unchecked(&self.lock) }
    }

    pub(crate) fn read(&self) -> RegReadGuard<'_> {
        RegReadGuard(self.lock().read(), &self.table)
    }

    pub(crate) fn try_read(&self) -> Option<RegReadGuard<'_>> {
        Some(RegReadGuard(self.lock().try_read()?, &self.table))
    }

    pub(crate) fn write(&self) -> RegWriteGuard<'_> {
        RegWriteGuard(self.lock().write(), &self.table)
    }

    pub(crate) fn try_write(&self) -> Option<RegWriteGuard<'_>> {
        Some(RegWriteGuard(self.lock().try_write()?, &self.table))
    }
}

pub(crate) struct RegReadGuard<'a>(EthrRwMutexReadGuard<'a>, &'a UnsafeCell<ProcessReg>);

impl Deref for RegReadGuard<'_> {
    type Target = ProcessReg;

    fn deref(&self) -> &ProcessReg {
        let Self(_lock, table) = self;
        // SAFETY: the guard holds a reader reference to the table.
        unsafe { &*table.get() }
    }
}

pub(crate) struct RegWriteGuard<'a>(EthrRwMutexWriteGuard<'a>, &'a UnsafeCell<ProcessReg>);

impl Deref for RegWriteGuard<'_> {
    type Target = ProcessReg;

    fn deref(&self) -> &ProcessReg {
        let Self(_lock, table) = self;
        // SAFETY: the guard holds the writer lock.
        unsafe { &*table.get() }
    }
}

impl DerefMut for RegWriteGuard<'_> {
    fn deref_mut(&mut self) -> &mut ProcessReg {
        let Self(_lock, table) = self;
        // SAFETY: the writer lock excludes every other reader or writer.
        unsafe { &mut *table.get() }
    }
}
