// Port of erts/emulator/beam/beam_load.c.

use crate::load::CodeMeta;
use arinsal_loader::Module;

/// Emits the prepared module body after its entries and imports have been resolved.
// Port of erts/emulator/beam/beam_load.c (load_code), OTP-29.1.1.
pub(crate) fn load_code(
    module: &mut Module,
    meta: &mut CodeMeta,
    literals: arinsal_beamjit::BeamFileLiterals,
) -> Option<arinsal_beamjit::CompileError> {
    // The BEAM was parsed in prepare_loading. erts does not parse it again here.
    let mut failure = None;
    if let Some((native, literal_area)) = crate::beamasm_integration::compile(
        &meta.beam,
        module,
        literals,
        crate::trace_bp::line_breakpoints_instrumented(),
        crate::code_ix::global(),
        &mut failure,
    ) {
        meta.beamasm = Some(native);
        meta.literal_area = Some(literal_area);
    }
    failure
}
