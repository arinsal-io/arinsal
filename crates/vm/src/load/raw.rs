//! The magic binary that carries the `LoaderState` of erts/emulator/beam/jit/load.h
//! ([`arinsal_beamops::LoaderState`]), and its executable region.
// Port of erts/emulator/beam/beam_load.c (erts_alloc_loader_state) and jit/asm_load.c
// (beam_load_finish_emit, beam_load_finalize_code, beam_load_prepared_dtor), OTP-29.1.1.

use super::LoadHdr;
use crate::beamasm_integration::CompiledVersion;
use arinsal_beam::BeamFile;
use arinsal_term::{Atom, Term};
use std::cell::UnsafeCell;
use std::ffi::c_void;
use std::ptr;
use std::sync::Arc;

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
// SAFETY: `executable_region` is an `Arc<CompiledVersion>` (`Send`); the loader state's tables
// are `PREPARED_CODE` blocks it owns, and its other pointer fields are null or non-owning
// pointers into the executable region.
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

    /// `stp->beam` after preparation.
    pub(super) fn beam(&self) -> &BeamFile {
        // SAFETY: the file is not written after preparation; `erts_finish_loading` holds the
        // code-load permission while it reads it.
        unsafe { &(*self.0.get()).beam }
    }

    /// `stp->module`.
    pub(super) fn module(&self) -> Atom {
        // SAFETY: written by the preparer before the magic reference is reachable.
        let word = unsafe { (*self.0.get()).module };
        Term::from_immed_word(word)
            .and_then(Term::as_atom)
            .expect("prepared module atom")
    }

    /// What `beam_load_finish_emit` leaves in the loader state: the code header it built
    /// (`load_hdr`), the executable region, its code header and `on_load` entry.
    // Port of erts/emulator/beam/jit/asm_load.c:972-1132 (beam_load_finish_emit), OTP-29.1.1.
    pub(super) fn finish_emit(&self, load_hdr: LoadHdr, mut native: Arc<CompiledVersion>) {
        Arc::get_mut(&mut native)
            .expect("the loader owns the code it emitted")
            .set_load_hdr(load_hdr);
        let on_load = native
            .on_load_address()
            .map_or(ptr::null(), |addr| addr as *const u8);
        let (start, end) = native.code_range();
        let code_hdr = native.code_header() as *const u8;
        // SAFETY: only the preparer writes `self` here, before the magic reference is
        // reachable, after its `stp_mut` borrow ended.
        let stp = unsafe { &mut *self.0.get() };
        debug_assert!(stp.executable_region.is_null());
        stp.code_hdr = code_hdr;
        stp.on_load = on_load;
        stp.loaded_size = (end - start) as u32;
        stp.max_opcode = stp.beam.code.max_opcode as u32;
        stp.executable_region = Arc::into_raw(native).cast::<c_void>();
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

    /// The transfer of `beam_load_finalize_code`: the code header the loader built moves to
    /// the module instance, and the executable region is no longer the loader's.
    // Port of erts/emulator/beam/jit/asm_load.c:1135-1275 (beam_load_finalize_code), OTP-29.1.1.
    pub(super) fn finalize_code(&self) -> (LoadHdr, Arc<CompiledVersion>) {
        // SAFETY: only the load-permission holder transfers ownership, following validation.
        let stp = unsafe { &mut *self.0.get() };
        let region = std::mem::replace(&mut stp.executable_region, ptr::null());
        assert!(!region.is_null(), "validated code header");
        stp.code_hdr = ptr::null();
        stp.writable_region = ptr::null_mut();
        // The code header of the executable region holds `are_nifs` now, and purge frees it
        // (`stp->load_hdr->are_nifs = NULL`).
        if let Some(load_hdr) = stp.load_hdr_mut() {
            load_hdr.are_nifs = 0;
        }
        // SAFETY: `region` came from `Arc::into_raw` in `finish_emit` and is taken back once.
        let mut native = unsafe { Arc::from_raw(region.cast::<CompiledVersion>()) };
        let load_hdr = Arc::get_mut(&mut native)
            .and_then(CompiledVersion::take_load_hdr)
            .expect("the code header of `finish_emit`");
        (load_hdr, native)
    }

    /// Frees what the loader still owns; safe to call more than once.
    // Port of erts/emulator/beam/jit/asm_load.c:221-316 (beam_load_prepared_dtor), OTP-29.1.1.
    pub(super) fn beam_load_prepared_dtor(&self) {
        // SAFETY: called by the code-load permission holder in `erts_finish_loading`, or by
        // the magic binary's destructor when no reference remains.
        let stp = unsafe { &mut *self.0.get() };
        let region = std::mem::replace(&mut stp.executable_region, ptr::null());
        stp.code_hdr = ptr::null();
        stp.writable_region = ptr::null_mut();
        if !region.is_null() {
            // SAFETY: `region` came from `Arc::into_raw` in `finish_emit` and was not taken;
            // dropping the uncommitted version purges its code (`beamasm_purge_module`).
            drop(unsafe { Arc::from_raw(region.cast::<CompiledVersion>()) });
        }
        stp.beam_load_prepared_dtor();
    }
}

impl Drop for LoaderState {
    fn drop(&mut self) {
        self.beam_load_prepared_dtor();
    }
}
