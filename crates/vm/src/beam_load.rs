// Port of erts/emulator/beam/beam_load.c.

use crate::load::PrepareLoadingError;

/// Emits the prepared module body after its entries and imports have been resolved.
// Port of erts/emulator/beam/beam_load.c (load_code), OTP-29.1.1.
pub(crate) fn load_code(
    state: &mut arinsal_beamops::LoaderState,
    input: &[u8],
) -> Result<(), PrepareLoadingError> {
    crate::beamasm_integration::compile(
        state,
        input,
        crate::trace_bp::line_breakpoints_instrumented(),
    )
    .map_err(PrepareLoadingError::Compile)
}
