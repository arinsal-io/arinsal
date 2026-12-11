//! Unit tests of `arinsal_term` (`crates/term/src/erl_bits.rs`), on the runtime of the one VM image.

use arinsal_term::erl_bits::*;
use arinsal_term::{TermBuilder, VecHeap};
use similar_asserts::assert_eq;

#[test]
fn byte_helpers_copy_the_significant_range() {
    let mut heap = VecHeap::new();
    let binary = TermBuilder::new(&mut heap).binary(&[0x12, 0x34, 0x56]);
    let mut bytes = [0; 2];

    assert_eq!(binary_bytes(binary), Some(vec![0x12, 0x34, 0x56]));
    assert_eq!(copy_binary_range(binary, 1, &mut bytes), Ok(()));
    assert_eq!(bytes, [0x34, 0x56]);
    assert_eq!(
        with_binary_bytes(binary, |view| view.bytes().unwrap().to_vec()),
        Some(vec![0x12, 0x34, 0x56])
    );
}

#[test]
fn copy_to_preserves_destination_bits_outside_the_range() {
    let mut heap = VecHeap::new();
    let bitstring = TermBuilder::new(&mut heap).bitstring(&[0b1011_0110, 0b1100_0000], 13);
    let mut destination = [0x55, 0x55];

    assert_eq!(
        copy_bitstring_range_to(bitstring, 1, &mut destination, 3, 9),
        Ok(())
    );
    assert_eq!(destination, [0x4d, 0xb5]);
}
