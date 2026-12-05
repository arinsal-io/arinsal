//! Port of erts/emulator/beam/beam_load.c (prepared magic binary), OTP-29.1.1.

use crate::load::PreparedLoading;
use arinsal_alloc::ethread::{ErtsMtx, EthrMutexGuard};
use arinsal_term::Atom;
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

// Port of erts/emulator/beam/jit/asm_load.c:215-322 (beam_load_prepared_dtor), OTP-29.1.1.
arinsal_term::magic_payload!(Prepared => beam_load_prepared_dtor);
pub(super) struct Prepared {
    has_on_load: UnsafeCell<bool>,
    /// `stp->code_hdr` is cleared when the prepared code is transferred to the module.
    state: UnsafeCell<Option<PreparedLoading>>,
}

// SAFETY: finish_loading holds the node's code-load permission for every access to state.
// The preparer sets on_load and initializes state before making the magic reference reachable.
// Other users can only read the immutable on_load flag. Dropping the last magic-binary
// reference excludes all accesses. The scheduler-less unit-test caller owns its references.
unsafe impl Sync for Prepared {}

impl Prepared {
    // Port of erts/emulator/beam/beam_load.c:75-97 (erts_alloc_loader_state), OTP-29.1.1.
    pub(super) fn new() -> Self {
        Self {
            has_on_load: UnsafeCell::new(false),
            state: UnsafeCell::new(None),
        }
    }

    // Port of erts/emulator/beam/beam_load.c:125-239 (erts_prepare_loading), OTP-29.1.1.
    pub(super) fn prepare(&self, code: PreparedLoading) {
        // SAFETY: only prepare_loading writes the state here, before it makes the magic ref.
        unsafe {
            self.has_on_load.get().write(code.has_on_load());
            *self.state.get() = Some(code);
        }
    }

    // Port of erts/emulator/beam/beam_load.c:337-351 (erts_has_code_on_load), OTP-29.1.1.
    pub(super) fn has_on_load(&self) -> bool {
        // SAFETY: the preparer set this field before making the magic reference.
        unsafe { *self.has_on_load.get() }
    }

    // Port of erts/emulator/beam/beam_load.c:355-372 (erts_module_for_prepared_code), OTP-29.1.1.
    pub(super) fn module_for_prepared_code(&self) -> Option<Atom> {
        // SAFETY: the caller of finish_stage holds the load permission across validation.
        unsafe { &*self.state.get() }
            .as_ref()
            .map(|state| state.module.name_atom)
    }

    // Port of erts/emulator/beam/jit/asm_load.c:1268-1271 (release the transferred code),
    // OTP-29.1.1.
    pub(super) fn take_code(&self) -> PreparedLoading {
        // SAFETY: only the load-permission holder transfers ownership, following validation.
        unsafe { &mut *self.state.get() }
            .take()
            .expect("validated code header")
    }
}
