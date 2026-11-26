//! Port of erts/emulator/beam/beam_load.c (prepared magic binary), OTP-29.1.1.

use crate::load::PreparedLoading;
use arinsal_term::Atom;
use std::cell::UnsafeCell;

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
