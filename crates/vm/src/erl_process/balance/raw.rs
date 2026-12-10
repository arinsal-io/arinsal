//! Port of erts/emulator/beam/erl_process.c (erts_init_scheduling and rqc_len_cmp), OTP-29.1.1.

use std::cell::UnsafeCell;
use std::ffi::{c_int, c_void};
use std::ops::{Deref, DerefMut};
use std::pin::Pin;
use std::ptr::NonNull;

use arinsal_alloc::ethread::{ErtsMtx, EthrMutexGuard};
use arinsal_alloc::typed::{ErtsAlcType, erts_alloc_enomem, erts_alloc_fnf, erts_free};

use super::{QueueBalance, RunQueueCompare};

/// One of the two fixed arrays allocated during `erts_init_scheduling`.
pub(super) struct BalanceArray<T: Copy>(NonNull<[T]>);

// SAFETY: the array owns its records and the balance update mutex serializes access.
unsafe impl<T: Copy + Send> Send for BalanceArray<T> {}

impl<T: Copy> BalanceArray<T> {
    /// No records: the static state before `erts_init_scheduling`, and a single run queue.
    pub(super) const EMPTY: Self = Self(NonNull::slice_from_raw_parts(NonNull::dangling(), 0));
}

impl<T: Copy + Default> BalanceArray<T> {
    // Port of erts/emulator/beam/erl_process.c:6201-6207 (erts_init_scheduling), OTP-29.1.1.
    pub(super) fn new(run_queues: usize) -> Self {
        const { assert!(size_of::<T>() != 0 && align_of::<T>() <= align_of::<u64>()) };
        if run_queues == 1 {
            return Self::EMPTY;
        }
        let bytes = size_of::<T>() * run_queues;
        let base = erts_alloc_fnf(ErtsAlcType::RUNQ_BLNS, bytes)
            .unwrap_or_else(|_| erts_alloc_enomem(ErtsAlcType::RUNQ_BLNS, bytes))
            .cast::<T>();
        // SAFETY: RUNQ_BLNS is word-aligned and T fits that alignment.
        // The block contains exactly run_queues records and is exclusively owned here.
        unsafe {
            for qix in 0..run_queues {
                base.as_ptr().add(qix).write(T::default());
            }
        }
        Self(NonNull::slice_from_raw_parts(base, run_queues))
    }
}

impl<T: Copy> Deref for BalanceArray<T> {
    type Target = [T];

    fn deref(&self) -> &[T] {
        // SAFETY: the slice contains initialized records and lives for the lifetime of self.
        unsafe { self.0.as_ref() }
    }
}

impl<T: Copy> DerefMut for BalanceArray<T> {
    fn deref_mut(&mut self) -> &mut [T] {
        // SAFETY: the exclusive borrow of self also covers the owned records.
        unsafe { self.0.as_mut() }
    }
}

impl<T: Copy> Drop for BalanceArray<T> {
    fn drop(&mut self) {
        if !self.0.is_empty() {
            erts_free(ErtsAlcType::RUNQ_BLNS, self.0.cast());
        }
    }
}

// Port of erts/emulator/beam/erl_process.c:5259 (check_balance), OTP-29.1.1.
pub(super) fn sort_run_queue_compare(compare: &mut [RunQueueCompare]) {
    // SAFETY: the slice is exclusively borrowed and qsort passes pointers to its records.
    unsafe {
        libc::qsort(
            compare.as_mut_ptr().cast(),
            compare.len(),
            size_of::<RunQueueCompare>(),
            Some(rqc_len_cmp),
        );
    }
}

// Port of erts/emulator/beam/erl_process.c:4747 (rqc_len_cmp), OTP-29.1.1.
extern "C" fn rqc_len_cmp(x: *const c_void, y: *const c_void) -> c_int {
    // SAFETY: qsort passes two initialized, naturally aligned RunQueueCompare records.
    unsafe { (*x.cast::<RunQueueCompare>()).len - (*y.cast::<RunQueueCompare>()).len }
}

/// A startup-sized balance array kept in a file static; only check_balance and
/// erts_init_scheduling touch it, both with `balance_info.update_mtx` held.
pub(super) struct BalanceStatic<T: Copy>(UnsafeCell<BalanceArray<T>>);

// SAFETY: every access goes through `BalanceLocked::workspaces`, which holds `update_mtx`.
unsafe impl<T: Copy + Send> Sync for BalanceStatic<T> {}

impl<T: Copy> BalanceStatic<T> {
    const fn empty() -> Self {
        Self(UnsafeCell::new(BalanceArray::EMPTY))
    }
}

// Port of erts/emulator/beam/erl_process.c:4738 (`static ErtsRunQueueBalance *run_queue_info`)
// and :4744 (`static ErtsRunQueueCompare *run_queue_compare`), OTP-29.1.1.
static RUN_QUEUE_INFO: BalanceStatic<QueueBalance> = BalanceStatic::empty();
static RUN_QUEUE_COMPARE: BalanceStatic<RunQueueCompare> = BalanceStatic::empty();

/// `balance_info.update_mtx` and the balance fields it protects.
// Port of erts/emulator/beam/erl_process.c:310 (balance_info.update_mtx), OTP-29.1.1.
pub(super) struct BalanceUpdate {
    update_mtx: ErtsMtx,
    state: UnsafeCell<super::BalanceState>,
}

// SAFETY: every access to the balance fields holds `update_mtx`.
unsafe impl Sync for BalanceUpdate {}

/// The balance fields under `balance_info.update_mtx`.
pub(super) struct BalanceLocked<'a> {
    _held: EthrMutexGuard<'a>,
    state: *mut super::BalanceState,
}

impl BalanceUpdate {
    // Port of erts/emulator/beam/erl_process.c (erts_init_scheduling: erts_mtx_init of
    // balance_info.update_mtx), OTP-29.1.1.
    pub(super) const fn new(state: super::BalanceState) -> Self {
        Self {
            update_mtx: ErtsMtx::new(),
            state: UnsafeCell::new(state),
        }
    }

    /// `erts_mtx_lock(&balance_info.update_mtx)`.
    pub(super) fn lock(&self) -> BalanceLocked<'_> {
        // SAFETY: `BalanceInfo` lives permanently in `BALANCE_INFO`, so `update_mtx` never moves.
        let update_mtx = unsafe { Pin::new_unchecked(&self.update_mtx) };
        BalanceLocked {
            _held: update_mtx.lock(),
            state: self.state.get(),
        }
    }
}

impl BalanceLocked<'_> {
    /// The fields under `update_mtx` together with the `run_queue_info` and
    /// `run_queue_compare` statics, which erts also reads and writes only with it held.
    pub(super) fn workspaces(
        &mut self,
    ) -> (
        &mut super::BalanceState,
        &mut BalanceArray<QueueBalance>,
        &mut BalanceArray<RunQueueCompare>,
    ) {
        // SAFETY: `_held` excludes every other access to the balance fields and both statics,
        // and the exclusive guard borrow makes these the only references.
        unsafe {
            (
                &mut *self.state,
                &mut *RUN_QUEUE_INFO.0.get(),
                &mut *RUN_QUEUE_COMPARE.0.get(),
            )
        }
    }
}

impl Deref for BalanceLocked<'_> {
    type Target = super::BalanceState;

    fn deref(&self) -> &Self::Target {
        // SAFETY: `_held` excludes every other access to the balance fields.
        unsafe { &*self.state }
    }
}

impl DerefMut for BalanceLocked<'_> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        // SAFETY: `_held` and the exclusive guard borrow make this the only reference.
        unsafe { &mut *self.state }
    }
}
