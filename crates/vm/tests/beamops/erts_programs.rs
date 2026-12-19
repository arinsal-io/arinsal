//! The transformation programs that the build generator compiles from `tab/*.tab` equal the ones
//! `beam_makeops` of OTP 29.1.1 holds after `group_tr` (dumped by a patched copy of the script run
//! with the JIT arguments for each architecture; `tests/fixtures/<arch>/erts_transform_programs.txt`),
//! once the instructions and rules beyond erts (`common::beyond_erts`) are taken out.

use crate::beyond_erts::Numbering;

#[test]
fn transform_programs_equal_the_ones_beam_makeops_compiles() {
    #[cfg(target_arch = "aarch64")]
    let expected = include_str!("fixtures/arm/erts_transform_programs.txt");
    #[cfg(target_arch = "x86_64")]
    let expected = include_str!("fixtures/x86/erts_transform_programs.txt");
    let tables = arinsal_beamops::erts_tables_dump();
    let actual = Numbering::of(&tables).programs(arinsal_beamops::erts_programs_dump());
    let expected_lines: Vec<&str> = expected.lines().collect();
    let actual_lines: Vec<&str> = actual.lines().collect();
    for (index, (want, got)) in expected_lines.iter().zip(&actual_lines).enumerate() {
        assert_eq!(want, got, "line {} of the program dump", index + 1);
    }
    assert_eq!(expected_lines.len(), actual_lines.len());
}
