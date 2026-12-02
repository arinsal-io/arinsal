//! Bitstring helpers of `erl_bits.c` that the encoders share.
use crate::Term;
use crate::raw::BinRef;
use crate::{BinaryRef, raw};

/// The range does not fit the bitstring or the output.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct BadRange;

/// `bitstring_size`: the bit length of a bitstring term, `None` for any other term.
// Port of erts/emulator/beam/erl_bits.h (bitstring_size), OTP-29.1.1.
#[inline]
pub fn bitstring_bit_len(term: Term) -> Option<usize> {
    BinRef::try_from(term).ok().map(BinRef::bit_len)
}

/// Run a read-only operation while a bitstring's bytes remain borrowed.
// Port of erts/emulator/beam/erl_bits.h (`ERTS_GET_BINARY_BYTES`), OTP-29.1.1.
pub fn with_binary_bytes<R>(
    term: Term,
    body: impl for<'h> FnOnce(BinaryRef<'h>) -> R,
) -> Option<R> {
    Some(body(raw::bif_arg_binary_ref(term)?))
}

/// Copy a byte-aligned binary's significant bytes.
// Port of erts/emulator/beam/erl_bits.h (`erts_get_aligned_binary_bytes`), OTP-29.1.1.
pub fn binary_bytes(term: Term) -> Option<Vec<u8>> {
    with_aligned_bytes(term, <[u8]>::to_vec)
}

/// Copy a byte range from a bitstring into an equally sized destination.
// Port of erts/emulator/beam/erl_bits.h (`ERTS_GET_BINARY_BYTES`), OTP-29.1.1.
pub fn copy_binary_range(term: Term, start: usize, output: &mut [u8]) -> Result<(), BadRange> {
    let bit_count = output.len().checked_mul(8).ok_or(BadRange)?;
    let start = start.checked_mul(8).ok_or(BadRange)?;
    copy_bitstring_range(term, start, output, bit_count)
}

/// Copy a bit range into a destination at an arbitrary bit offset, preserving its other bits.
// Port of erts/emulator/beam/erl_bits.c (erts_copy_bits_fwd), OTP-29.1.1.
pub fn copy_bitstring_range_to(
    term: Term,
    source_start: usize,
    destination: &mut [u8],
    destination_start: usize,
    bit_count: usize,
) -> Result<(), BadRange> {
    let view = BinRef::try_from(term).map_err(|_| BadRange)?;
    source_start
        .checked_add(bit_count)
        .filter(|&end| end <= view.bit_len())
        .ok_or(BadRange)?;
    let source_start = view.start_bit().checked_add(source_start).ok_or(BadRange)?;
    copy_binary_to_buffer(
        destination,
        destination_start,
        view.window(),
        source_start,
        bit_count,
    )
}

/// `copy_binary_to_buffer`: copy `bit_count` bits of `source` from bit `source_start` to bit
/// `destination_start` of `destination`, preserving the other bits.
// Port of erts/emulator/beam/erl_bits.h (copy_binary_to_buffer) and erl_bits.c
// (erts_copy_bits_fwd), OTP-29.1.1.
#[inline]
pub fn copy_binary_to_buffer(
    destination: &mut [u8],
    destination_start: usize,
    source: &[u8],
    source_start: usize,
    bit_count: usize,
) -> Result<(), BadRange> {
    let destination_bits = destination.len().checked_mul(8).ok_or(BadRange)?;
    let destination_end = destination_start
        .checked_add(bit_count)
        .filter(|&end| end <= destination_bits)
        .ok_or(BadRange)?;
    if bit_count == 0 {
        return Ok(());
    }
    if (destination_start | source_start | bit_count).is_multiple_of(8) {
        let byte_count = bit_count / 8;
        let source_byte = source_start / 8;
        let destination_byte = destination_start / 8;
        destination[destination_byte..destination_byte + byte_count].copy_from_slice(
            source
                .get(source_byte..source_byte + byte_count)
                .ok_or(BadRange)?,
        );
        return Ok(());
    }
    raw::copy_bits_fwd(
        destination,
        destination_start,
        destination_end,
        source,
        source_start,
        bit_count,
    )
}

/// The bytes of a byte-sized binary, copied to an aligned buffer when the binary starts
/// inside a byte; `None` for a bitstring with tail bits or any other term.
// Port of erts/emulator/beam/erl_bits.h (erts_get_aligned_binary_bytes_extra), OTP-29.1.1.
#[inline]
pub fn with_aligned_bytes<R>(term: Term, f: impl FnOnce(&[u8]) -> R) -> Option<R> {
    let view = raw::bif_arg_binary_ref(term)?;
    let bits = view.bit_len();
    if !bits.is_multiple_of(8) {
        return None;
    }
    let offset = view.start_bit();
    let bytes = view.bytes();
    if !offset.is_multiple_of(8) {
        return Some(raw::with_unaligned_binary_bytes(bytes, offset, bits, f));
    }
    let start = offset / 8;
    Some(f(&bytes[start..start + bits / 8]))
}

/// Copy `bit_count` bits of `term` from bit `start` into `output`, most significant bit first,
/// zero-filling the rest of `output`.
// Port of erts/emulator/beam/erl_bits.c (erts_copy_bits_fwd), OTP-29.1.1.
pub fn copy_bitstring_range(
    term: Term,
    start: usize,
    output: &mut [u8],
    bit_count: usize,
) -> Result<(), BadRange> {
    let view = BinRef::try_from(term).map_err(|_| BadRange)?;
    let output_bits = output.len().checked_mul(8).ok_or(BadRange)?;
    if bit_count > output_bits
        || start
            .checked_add(bit_count)
            .is_none_or(|end| end > view.bit_len())
    {
        return Err(BadRange);
    }
    let source_start = view.start_bit().checked_add(start).ok_or(BadRange)?;
    let window = view.window();
    if source_start.is_multiple_of(8) && bit_count.is_multiple_of(8) {
        let from = source_start / 8;
        let byte_count = bit_count / 8;
        let source_end = from.checked_add(byte_count).ok_or(BadRange)?;
        output[..byte_count].copy_from_slice(window.get(from..source_end).ok_or(BadRange)?);
        output[byte_count..].fill(0);
    } else {
        output.fill(0);
        for index in 0..bit_count {
            let source = source_start + index;
            let bit = (window[source / 8] >> (7 - source % 8)) & 1;
            output[index / 8] |= bit << (7 - index % 8);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{TermBuilder, VecHeap};
    use similar_asserts::assert_eq;

    #[test]
    fn byte_helpers_copy_the_significant_range() {
        let mut heap = VecHeap::new();
        let binary = TermBuilder::new(&mut heap)
            .binary(&[0x12, 0x34, 0x56])
            .unwrap();
        let mut bytes = [0; 2];

        assert_eq!(binary_bytes(binary), Some(vec![0x12, 0x34, 0x56]));
        assert_eq!(copy_binary_range(binary, 1, &mut bytes), Ok(()));
        assert_eq!(bytes, [0x34, 0x56]);
        assert_eq!(
            with_binary_bytes(binary, |view| view.bytes().to_vec()),
            Some(vec![0x12, 0x34, 0x56])
        );
    }

    #[test]
    fn copy_to_preserves_destination_bits_outside_the_range() {
        let mut heap = VecHeap::new();
        let bitstring = TermBuilder::new(&mut heap)
            .bitstring(&[0b1011_0110, 0b1100_0000], 13)
            .unwrap();
        let mut destination = [0x55, 0x55];

        assert_eq!(
            copy_bitstring_range_to(bitstring, 1, &mut destination, 3, 9),
            Ok(())
        );
        assert_eq!(destination, [0x4d, 0xb5]);
    }
}
