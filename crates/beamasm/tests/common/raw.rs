//! Borrowed BeamAsm file literals for byte tests.

use arinsal_beamasm::module::BeamModuleAssembler;
use arinsal_beamops::BeamFileLiterals;

pub fn emit_with_file<R>(
    assembler: &mut BeamModuleAssembler,
    file: &BeamFileLiterals,
    emit: impl FnOnce(&mut BeamModuleAssembler) -> R,
) -> R {
    // SAFETY: the guard fixtures emit instructions in place and do not retain the assembler.
    unsafe { assembler.with_beam_file(file, emit) }
}
