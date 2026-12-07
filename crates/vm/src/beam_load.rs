// Port of erts/emulator/beam/beam_load.c.

use crate::beamasm_integration::CompiledVersion;
use crate::load::PrepareLoadingError;
use arinsal_loader::Module;
use std::sync::Arc;

/// Emits the prepared module body after its entries and imports have been resolved.
// Port of erts/emulator/beam/beam_load.c (load_code), OTP-29.1.1.
pub(crate) fn load_code(
    beam: &arinsal_beam::BeamFile,
    module: &mut Module,
    literals: arinsal_beamjit::BeamFileLiterals,
) -> Result<(Arc<CompiledVersion>, arinsal_term::LiteralAreaOwner), PrepareLoadingError> {
    let mut failure = None;
    crate::beamasm_integration::compile(
        beam,
        module,
        literals,
        crate::trace_bp::line_breakpoints_instrumented(),
        &mut failure,
    )
    .ok_or_else(|| {
        failure.map_or(
            PrepareLoadingError::MissingNative,
            PrepareLoadingError::Compile,
        )
    })
}
