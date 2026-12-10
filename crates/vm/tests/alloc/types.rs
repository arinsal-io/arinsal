//! Tests of `arinsal_alloc::types`.

use arinsal_alloc::types::ALLOCATION_TYPES;

#[test]
fn generated_values_match_otp_29_unix_beamasm_numbers() {
    let mut expected = include_str!("fixtures/otp-29.1.1-alloc-types-unix.txt")
        .lines()
        .filter(|line| !line.starts_with('#'))
        .map(|line| {
            let (name, word) = line.split_once(' ').expect("OTP allocation type and word");
            (name, word.parse::<u32>().expect("OTP allocation type word"))
        })
        .collect::<Vec<_>>();
    let mut actual = ALLOCATION_TYPES
        .iter()
        .map(|entry| (entry.name, entry.value))
        .collect::<Vec<_>>();
    expected.sort_unstable();
    actual.sort_unstable();
    similar_asserts::assert_eq!(actual, expected);
}
