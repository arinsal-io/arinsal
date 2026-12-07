// Port of erts/emulator/beam/beam_load.c.

use crate::beamasm_integration::CompiledVersion;
use crate::load::PrepareLoadingError;
use arinsal_loader::Module;
use std::sync::Arc;

/// Emits the prepared module body after its entries and imports have been resolved.
// Port of erts/emulator/beam/beam_load.c (load_code), OTP-29.1.1.
pub(crate) fn load_code(
    state: &mut arinsal_beamops::LoaderState,
    input: &[u8],
    module: &mut Module,
) -> Result<(Arc<CompiledVersion>, arinsal_term::LiteralAreaOwner), PrepareLoadingError> {
    let mut failure = None;
    crate::beamasm_integration::compile(
        state,
        input,
        module,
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
