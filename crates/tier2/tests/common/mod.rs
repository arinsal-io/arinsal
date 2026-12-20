use arinsal_beamops::{BeamReplaySource, CoverageMode, LoaderState};
use arinsal_term::LiteralAreaOwner;
use arinsal_tier2::image::ReplayedModule;

/// Replay a fixture with the literal area its baseline load produced.
pub fn recorded(
    jit: &arinsal_beamjit::BeamJit,
    beam: &[u8],
) -> (ReplayedModule, LiteralAreaOwner, BeamReplaySource) {
    let mut stp = Box::new(LoaderState::new());
    let chunks = arinsal_beamops::beamfile_read(beam, &mut stp.beam).expect("fixture BEAM file");
    arinsal_beamjit::beam_load_prepare_emit(jit, &mut stp, None, false, CoverageMode::None)
        .expect("prepare emission");
    arinsal_beamjit::load_code(&mut stp, beam).expect("emit fixture");
    let area = arinsal_beam::beamfile_move_literals(&mut stp.beam);
    let source = arinsal_beamops::capture_tier2_source(&stp.beam, &chunks, area.range());
    arinsal_beamjit::beamasm_delete_assembler(&mut stp);
    let mut replayed = ReplayedModule::new(
        jit,
        &source,
        stp.beam.checksum,
        false,
        CoverageMode::None,
        None,
    );
    replayed.bind_literals(area.range().0);
    (replayed, area, source)
}
