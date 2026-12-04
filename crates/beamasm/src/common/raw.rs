//! `BeamModuleAssembler::beam`, the file it is currently emitting.
//! Port of erts/emulator/beam/jit/{arm,x86}/beam_asm_module.cpp, OTP-29.1.1.

#[cfg(target_arch = "aarch64")]
use crate::arm::module::BeamModuleAssembler;
#[cfg(target_arch = "x86_64")]
use crate::x86::beam_asm_module::BeamModuleAssembler;
use arinsal_beamops::BeamFileLiterals;

#[derive(Debug, Default)]
pub(crate) struct BeamFileRef(usize);

impl BeamFileRef {
    pub(crate) fn literal(&self, index: i64) -> u64 {
        assert_ne!(self.0, 0, "literal access requires a BEAM file");
        // SAFETY: the module emitter borrows the file for the duration of emission.
        let file = unsafe { &*std::ptr::with_exposed_provenance::<BeamFileLiterals>(self.0) };
        file.get(index).expect("loaded literal index").tagged_word()
    }
}

struct ClearBeamFile(*mut BeamModuleAssembler);

impl Drop for ClearBeamFile {
    fn drop(&mut self) {
        // SAFETY: the scope owns the exclusive assembler borrow, which outlives this guard.
        unsafe { (*self.0).beam_file = BeamFileRef::default() };
    }
}

impl BeamModuleAssembler {
    /// Borrows the file's literal table for emission. Patch-only operations use indices.
    ///
    /// # Safety
    /// `emit` must leave the assembler in place and may not transfer it out of the scope.
    // Port of erts/emulator/beam/jit/beam_jit_main.cpp (beamasm_new_assembler), OTP-29.1.1.
    pub unsafe fn with_beam_file<R>(
        &mut self,
        file: &BeamFileLiterals,
        emit: impl FnOnce(&mut Self) -> R,
    ) -> R {
        self.beam_file = BeamFileRef(std::ptr::from_ref(file).expose_provenance());
        let assembler = std::ptr::from_mut(self);
        let scope = ClearBeamFile(assembler);
        // SAFETY: this is a temporary reborrow, and the guard clears the pointer on return.
        let result = emit(unsafe { &mut *assembler });
        drop(scope);
        result
    }
}

#[cfg(test)]
pub(crate) fn assemble_with_literals<R>(
    assembler: &mut BeamModuleAssembler,
    file: &BeamFileLiterals,
    emit: impl FnOnce(&mut BeamModuleAssembler) -> R,
) -> R {
    // SAFETY: the module-assembler tests borrow the assembler only to emit or sort operands.
    unsafe { assembler.with_beam_file(file, emit) }
}
