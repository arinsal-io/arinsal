//! The BEAM file reader (`beamfile_read`, erts/emulator/beam/beam_file.c) against the installed
//! OTP and Elixir modules, OTP's `beam_lib` and `beam_disasm`, and erts' answers to files it
//! rejects.

mod checksum;
#[path = "../common/mod.rs"]
mod common;
mod corpus;
mod differential;
mod disasm_operands;
mod format;
mod support;
mod wide_bit_size;
use arinsal_term_test_symbols as _;

/// `arinsal_beamops::disasm::read`; the test set up the runtime first.
pub(crate) fn read(bytes: &[u8]) -> Result<arinsal_beamops::disasm::Disassembly, String> {
    arinsal_beamops::disasm::read(bytes)
}

/// `beamfile_read` of `bytes`; the test set up the runtime first.
pub(crate) fn beamfile_read(bytes: &[u8]) -> Result<(), arinsal_beamops::BeamFileReadError> {
    let mut beam = arinsal_beam::BeamFile::default();
    arinsal_beamops::beamfile_read(bytes, &mut beam)
}
