//! The magic binary that carries the `LoaderState` of erts/emulator/beam/jit/load.h
//! ([`arinsal_beamops::LoaderState`]), and its executable region.
// Port of erts/emulator/beam/beam_load.c (erts_alloc_loader_state) and jit/asm_load.c
// (beam_load_finish_emit, beam_load_finalize_code, beam_load_prepared_dtor), OTP-29.1.1.

use arinsal_term::{Atom, Term};
use std::cell::UnsafeCell;
use std::ptr;

// Port of erts/emulator/beam/jit/asm_load.c:215-316 (beam_load_prepared_dtor), OTP-29.1.1.
arinsal_term::magic_payload!(LoaderState => beam_load_prepared_dtor);
/// Magic binary payload of `erts_alloc_loader_state` (`LoaderState` of `beam/jit/load.h`).
#[repr(transparent)]
pub(crate) struct LoaderState(UnsafeCell<arinsal_beamops::LoaderState>);

const _: () = {
    assert!(std::mem::size_of::<LoaderState>() == 568);
    assert!(std::mem::align_of::<LoaderState>() == 8);
};

// SAFETY: the preparer writes the fields before the magic reference is reachable;
// `erts_finish_loading` holds the node's code-load permission for every later write
// (`finalize_code`, `beam_load_prepared_dtor`); other users only read `on_load`, `module` and
// `code_hdr`, which are not written after preparation until the code-load permission holder
// finishes the load. Dropping the last magic reference excludes all accesses.
unsafe impl Sync for LoaderState {}
// SAFETY: `executable_region` / `writable_region` are the span of the emitted code, which
// the state owns until `beam_load_finalize_code` or `beam_load_prepared_dtor` gives it up; the
// loader state's tables are `PREPARED_CODE` blocks it owns, and its other pointer fields are
// null or non-owning pointers into the executable region.
unsafe impl Send for LoaderState {}

impl LoaderState {
    // Port of erts/emulator/beam/beam_load.c:77-96 (erts_alloc_loader_state), OTP-29.1.1.
    pub(super) fn new() -> Self {
        Self(UnsafeCell::new(arinsal_beamops::LoaderState::new()))
    }

    /// `stp->module = *modp; stp->group_leader = group_leader;`
    // Port of erts/emulator/beam/beam_load.c:132-134 (erts_prepare_loading), OTP-29.1.1.
    pub(super) fn set_module(&self, module: Atom, group_leader: Term) {
        let stp = self.0.get();
        // SAFETY: only the preparer writes here, before the magic reference is reachable; the
        // writes go through the fields, not a reference to the whole state.
        unsafe {
            (*stp).module = Term::atom(module).word();
            (*stp).group_leader = group_leader.word();
        }
    }

    /// `stp` for `beamfile_read` and the emit. Only the preparer calls this, once, and holds
    /// the reference until `finish_emit`.
    #[allow(clippy::mut_from_ref)]
    pub(super) fn stp_mut(&self) -> &mut arinsal_beamops::LoaderState {
        // SAFETY: only the preparer reaches the state before the magic reference is reachable,
        // and it ends the borrow before `finish_emit`.
        unsafe { &mut *self.0.get() }
    }

    /// `stp` after preparation, for `beam_load_finalize_code` (`stp->ba`, `stp->beam`,
    /// `stp->lambda_literals`).
    pub(super) fn stp(&self) -> &arinsal_beamops::LoaderState {
        // SAFETY: as for `beam`: not written after preparation, and the finalizer holds the
        // code-load permission.
        unsafe { &*self.0.get() }
    }

    /// `stp->module`.
    pub(super) fn module(&self) -> Atom {
        // SAFETY: written by the preparer before the magic reference is reachable.
        let word = unsafe { (*self.0.get()).module };
        Term::from_immed_word(word)
            .and_then(Term::as_atom)
            .expect("prepared module atom")
    }

    // Port of erts/emulator/beam/beam_load.c:338-349 (erts_has_code_on_load), OTP-29.1.1.
    pub(crate) fn has_on_load(&self) -> bool {
        // SAFETY: the preparer set `on_load` before the magic reference is reachable, and
        // `beam_load_finalize_code` keeps it.
        unsafe { !(*self.0.get()).on_load.is_null() }
    }

    // Port of erts/emulator/beam/beam_load.c:355-370 (erts_module_for_prepared_code), OTP-29.1.1.
    pub(crate) fn module_for_prepared_code(&self) -> Option<Atom> {
        // SAFETY: the caller of `finish_stage` holds the load permission across validation.
        let stp = unsafe { &*self.0.get() };
        if !stp.code_hdr.is_null() {
            Term::from_immed_word(stp.module)?.as_atom()
        } else {
            None
        }
    }

    /// The transfer of `beam_load_finalize_code`: the executable region, and the literal area,
    /// `are_nifs` and coverage tables its code header points at, are no longer the loader's;
    /// the module instance holds them (`inst_p->executable_region`, `writable_region`,
    /// `code_hdr`, `code_length`).
    // Port of erts/emulator/beam/jit/asm_load.c:1135-1275 (beam_load_finalize_code), OTP-29.1.1.
    pub(super) fn finalize_code(&self) -> crate::module::ModuleInstance {
        // SAFETY: only the load-permission holder transfers ownership, following validation.
        let stp = unsafe { &mut *self.0.get() };
        let region = std::mem::replace(&mut stp.executable_region, ptr::null());
        assert!(!region.is_null(), "validated code header");
        let code_hdr = std::mem::replace(&mut stp.code_hdr, ptr::null());
        let writable = std::mem::replace(&mut stp.writable_region, ptr::null_mut());
        // The code header of the executable region holds the literal area, `are_nifs` and the
        // coverage tables now, and purge frees them.
        stp.release_code_tables();
        crate::module::ModuleInstance::new(
            region as usize,
            writable as usize,
            code_hdr as usize,
            stp.loaded_size as usize,
        )
    }

    /// Frees what the loader still owns; safe to call more than once.
    // Port of erts/emulator/beam/jit/asm_load.c:221-316 (beam_load_prepared_dtor), OTP-29.1.1.
    pub(super) fn beam_load_prepared_dtor(&self) {
        // SAFETY: called by the code-load permission holder in `erts_finish_loading`, or by
        // the magic binary's destructor when no reference remains.
        let stp = unsafe { &mut *self.0.get() };
        arinsal_beamjit::beamasm_delete_assembler(stp);
        let region = std::mem::replace(&mut stp.executable_region, ptr::null());
        stp.code_hdr = ptr::null();
        let writable = std::mem::replace(&mut stp.writable_region, ptr::null_mut());
        if !region.is_null() {
            // The uncommitted code is freed.
            crate::beamasm_integration::beamasm_purge_module(
                region as usize,
                writable as usize,
                stp.loaded_size as usize,
            );
        }
        stp.beam_load_prepared_dtor();
    }
}

impl Drop for LoaderState {
    fn drop(&mut self) {
        self.beam_load_prepared_dtor();
    }
}
