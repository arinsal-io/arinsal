//! Tests of `arinsal_alloc::types`.

use arinsal_alloc::types::ALLOCATION_TYPES;

#[test]
fn generated_values_match_otp_29_beamasm_numbers() {
    for (name, value) in [("PROC", 26_328), ("DB_TABLE", 25_159), ("NIF", 29_419)] {
        assert_eq!(
            ALLOCATION_TYPES
                .iter()
                .find(|entry| entry.name == name)
                .map(|entry| entry.value),
            Some(value)
        );
    }
}
