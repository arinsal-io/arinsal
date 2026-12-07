//! Port of erts/emulator/beam/beam_code.h (`BeamCodeHeader`, `BeamCodeLineTab`), OTP-29.1.1:
//! the layout every BeamAsm module image starts with, shared by the x86 and arm loaders.

pub use arinsal_beamops::BeamCodeHeader;

/// Words of `struct BeamCodeLineTab_` before the flexible `func_tab[]`.
/// `fname_ptr` (8), `loc_size` (4), pad (4), `loc_tab` (8).
// Port of erts/emulator/beam/beam_code.h:143-151 (struct BeamCodeLineTab_), OTP-29.1.1.
pub const BEAM_CODE_LINE_TAB_HEADER_BYTES: usize = 24;
