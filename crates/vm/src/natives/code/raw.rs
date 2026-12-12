//! Port of erts/emulator/beam/beam_bif_load.c (purge_state, committer_state), OTP-29.1.1.

use arinsal_alloc::ethread::{ErtsMtx, EthrMutexGuard};
use std::cell::UnsafeCell;
use std::ops::{Deref, DerefMut};
use std::pin::Pin;
use std::sync::atomic::Ordering;

/// `ErtsPurgeState` of beam_bif_load.c: `mtx` and the purge fields it protects.
// Port of erts/emulator/beam/beam_bif_load.c:50-66 (purge_state), OTP-29.1.1.
pub(crate) struct PurgeState {
    mtx: ErtsMtx,
    inner: UnsafeCell<super::PurgeInner>,
}

// SAFETY: every access to the purge fields holds `mtx`.
unsafe impl Sync for PurgeState {}

/// The purge fields under `purge_state.mtx`.
pub(super) struct PurgeLocked {
    _held: EthrMutexGuard<'static>,
    inner: *mut super::PurgeInner,
}

impl PurgeState {
    // Port of erts/emulator/beam/beam_bif_load.c (erts_beam_bif_load_init: erts_mtx_init of
    // purge_state.mtx), OTP-29.1.1.
    pub(super) const fn new(inner: super::PurgeInner) -> Self {
        Self {
            mtx: ErtsMtx::new(),
            inner: UnsafeCell::new(inner),
        }
    }

    /// `erts_mtx_lock(&purge_state.mtx)`.
    pub(super) fn lock(&'static self) -> PurgeLocked {
        PurgeLocked {
            _held: Pin::static_ref(&self.mtx).lock(),
            inner: self.inner.get(),
        }
    }
}

impl Deref for PurgeLocked {
    type Target = super::PurgeInner;

    fn deref(&self) -> &super::PurgeInner {
        // SAFETY: `_held` excludes every other access to the purge fields.
        unsafe { &*self.inner }
    }
}

impl DerefMut for PurgeLocked {
    fn deref_mut(&mut self) -> &mut super::PurgeInner {
        // SAFETY: `_held` and the exclusive guard borrow make this the only reference.
        unsafe { &mut *self.inner }
    }
}

impl super::CommitterState {
    // Port of erts/emulator/beam/beam_bif_load.c (staging_epilogue), OTP-29.1.1.
    pub(super) fn save_stager(&self, stager: crate::ProcRef) {
        debug_assert!(self.stager.load(Ordering::Relaxed).is_null());
        self.stager.store(stager.into_raw(), Ordering::Relaxed);
    }

    // Port of erts/emulator/beam/beam_bif_load.c (commit_code_ix), OTP-29.1.1.
    pub(super) fn take_stager(&self) -> crate::ProcRef {
        let stager = self.stager.swap(std::ptr::null_mut(), Ordering::Relaxed);
        // SAFETY: save_stager retained this Process and only the publication callback takes it.
        unsafe { crate::ProcRef::from_raw(stager) }
    }
}

/// Defer the literal collector wakeup when the caller's lock set is unknown.
// Port of erts/emulator/beam/beam_bif_load.c:1720 (erts_unblock_release_literal_area), OTP-29.1.1.
pub(super) fn schedule_wakeup_literal_area_collector(sid: usize) {
    // SAFETY: wakeup_literal_area_collector ignores the NULL argument.
    unsafe {
        crate::erts_schedule_misc_aux_work(
            sid,
            super::wakeup_literal_area_collector,
            std::ptr::null_mut(),
        )
    };
}
