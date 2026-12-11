//! Unit tests of `arinsal_term` (`crates/term/src/bits.rs`), on the runtime of the one VM image.

use arinsal_term::raw::{BinRef, UninitBitstringWithAddress, erts_get_bitstring_ref};
use arinsal_term::{
    SUB_BITS_VOLATILE, TermBuilder, VecHeap, binary_span, sub_bits_flags, writable_extend_private,
    writable_finalize,
};

#[test]
fn allocate_bits_keeps_the_returned_payload_address() {
    arinsal_vm::nif_test_support::start_nif_test_scheduler();
    let mut heap = VecHeap::new();
    let expected = [0xa5; 8];
    let term = {
        let mut output = UninitBitstringWithAddress::allocate_bits(&mut heap, 64);
        let term = output.term();
        output.with_bytes_mut(|bytes| bytes.copy_from_slice(&expected));
        term
    };
    assert!(
        arinsal_term::raw::erts_get_bitstring_ref(term)
            .unwrap()
            .br
            .is_null()
    );
    similar_asserts::assert_eq!(BinRef::try_from(term).unwrap().window(), &expected);

    let expected = [0x5a; 65];
    let term = {
        let mut output = UninitBitstringWithAddress::allocate_bits(&mut heap, 520);
        let term = output.term();
        output.with_bytes_mut(|bytes| bytes.copy_from_slice(&expected));
        term
    };
    similar_asserts::assert_eq!(BinRef::try_from(term).unwrap().window(), &expected);
}

#[test]
fn extend_keeps_the_writer_and_grows_the_visible_length() {
    arinsal_vm::nif_test_support::start_nif_test_scheduler();
    let mut heap = VecHeap::new();
    let bin = TermBuilder::new(&mut heap).writable_binary(b"ab", 16, 64);
    similar_asserts::assert_eq!(writable_extend_private(bin, 24).unwrap(), true);
    similar_asserts::assert_eq!(BinRef::try_from(bin).unwrap().bit_len(), 24);
}

#[test]
fn extend_from_a_non_byte_cursor() {
    arinsal_vm::nif_test_support::start_nif_test_scheduler();
    let mut heap = VecHeap::new();
    let bin = TermBuilder::new(&mut heap).writable_binary(&[0xf0], 4, 64);
    similar_asserts::assert_eq!(writable_extend_private(bin, 12).unwrap(), true);
    similar_asserts::assert_eq!(BinRef::try_from(bin).unwrap().bit_len(), 12);
}

#[test]
fn extend_grows_a_tight_buffer() {
    arinsal_vm::nif_test_support::start_nif_test_scheduler();
    let mut heap = VecHeap::new();
    let bin = TermBuilder::new(&mut heap).writable_binary(b"ab", 16, 2);
    similar_asserts::assert_eq!(writable_extend_private(bin, 24).unwrap(), true);
    similar_asserts::assert_eq!(BinRef::try_from(bin).unwrap().bit_len(), 24);
}

#[test]
fn refc_binary_payload_alloc_is_infallible_for_a_live_size() {
    arinsal_vm::nif_test_support::start_nif_test_scheduler();
    let mut binary = arinsal_term::RefcBinary::new_uninit(24);
    similar_asserts::assert_eq!(binary.len(), 24);
    binary.bytes_mut_unique().unwrap().fill(7);
    similar_asserts::assert_eq!(binary.bytes(), &[7; 24]);
    assert!(arinsal_term::RefcBinary::new_uninit_fnf(usize::MAX / 8 + 1).is_none());
    assert!(arinsal_term::RefcBinary::drv_alloc_fnf(usize::MAX / 8 + 1).is_none());
}

#[test]
fn empty_prefix_can_reserve_a_private_append_byte() {
    arinsal_vm::nif_test_support::start_nif_test_scheduler();
    let mut heap = VecHeap::new();
    let result = TermBuilder::new(&mut heap).writable_binary_with_prefix(&[], 8, 8);
    assert!(result.is_ok());
    let (term, address) = result.unwrap();
    assert!(arinsal_term::is_writable_binary(term));
    assert!(address != 0);
}

#[test]
fn writable_bitstring_places_sub_bits_before_bin_ref_and_pins_each_handle() {
    arinsal_vm::nif_test_support::start_nif_test_scheduler();
    let mut heap = VecHeap::new();
    let mut builder = TermBuilder::new(&mut heap);
    let bytes = [0xa5; 64];
    let previous = builder.writable_binary(&bytes, bytes.len() * 8, 256);
    let previous_address = (previous.tagged_word() - 2) as usize;
    similar_asserts::assert_eq!(
        erts_get_bitstring_ref(previous).unwrap().br as usize,
        previous_address + 5 * size_of::<u64>(),
    );

    let current = builder
        .writable_successor(previous, 128 * 8)
        .unwrap()
        .unwrap();
    similar_asserts::assert_eq!(sub_bits_flags(previous), SUB_BITS_VOLATILE);
    writable_finalize(current);
    similar_asserts::assert_eq!(sub_bits_flags(previous), SUB_BITS_VOLATILE);
    writable_finalize(previous);
    similar_asserts::assert_eq!(sub_bits_flags(previous), 0);
    similar_asserts::assert_eq!(binary_span(previous).unwrap().bytes(), &bytes);
}
