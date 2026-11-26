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
    erts_copy_bits_fwd(
        destination,
        destination_start,
        destination_end,
        source,
        source_start,
        bit_count,
    )
}

// Port of erts/emulator/beam/erl_bits.c (erts_copy_bits_fwd), OTP-29.1.1.
fn erts_copy_bits_fwd(
    destination: &mut [u8],
    destination_start: usize,
    destination_end: usize,
    source: &[u8],
    source_start: usize,
    bit_count: usize,
) -> Result<(), BadRange> {
    let source = source.get(source_start / 8..).ok_or(BadRange)?;
    let destination = destination
        .get_mut(destination_start / 8..)
        .ok_or(BadRange)?;
    let mut source_index = 0;
    let mut destination_index = 0;
    let source_offset = source_start % 8;
    let destination_offset = destination_start % 8;
    let destination_end_offset = destination_end % 8;
    let left_mask = if destination_offset == 0 {
        0
    } else {
        0xff >> destination_offset
    };
    let right_mask = if destination_end_offset == 0 {
        0
    } else {
        (((1_u16 << destination_end_offset) - 1) << (8 - destination_end_offset)) as u8
    };

    if destination_offset + bit_count < 8 {
        let mask = if left_mask & right_mask != 0 {
            left_mask & right_mask
        } else {
            left_mask | right_mask
        };
        let mut bits = if source_offset == destination_offset {
            u16::from(source[source_index])
        } else if source_offset > destination_offset {
            let shift = source_offset - destination_offset;
            let mut bits = u16::from(source[source_index]) << shift;
            if source_offset + bit_count > 8 {
                let next = source.get(source_index + 1).ok_or(BadRange)?;
                bits |= u16::from(*next) >> (8 - shift);
            }
            bits
        } else {
            u16::from(source[source_index]) >> (destination_offset - source_offset)
        };
        bits &= 0xff;
        destination[destination_index] =
            (bits as u8 & mask) | (destination[destination_index] & !mask);
        return Ok(());
    }

    let mut count = if left_mask == 0 {
        bit_count >> 3
    } else {
        (bit_count - (8 - destination_offset)) >> 3
    };

    if source_offset == destination_offset {
        if left_mask != 0 {
            destination[destination_index] =
                (source[source_index] & left_mask) | (destination[destination_index] & !left_mask);
            destination_index += 1;
            source_index += 1;
        }
        if count != 0 {
            let source_end = source_index + count;
            let destination_end = destination_index + count;
            destination[destination_index..destination_end]
                .copy_from_slice(&source[source_index..source_end]);
            destination_index = destination_end;
            source_index = source_end;
        }
        if right_mask != 0 {
            destination[destination_index] = (source[source_index] & right_mask)
                | (destination[destination_index] & !right_mask);
        }
        return Ok(());
    }

    let (mut bits, left_shift, right_shift) = if source_offset > destination_offset {
        let left_shift = source_offset - destination_offset;
        let right_shift = 8 - left_shift;
        let bits = u16::from(source[source_index]);
        if source_offset + bit_count > 8 {
            source_index += 1;
        }
        (bits, left_shift, right_shift)
    } else {
        let right_shift = destination_offset - source_offset;
        (0, 8 - right_shift, right_shift)
    };

    if left_mask != 0 {
        let first = bits << left_shift;
        bits = u16::from(source[source_index]);
        source_index += 1;
        let first = (first | (bits >> right_shift)) as u8;
        destination[destination_index] =
            (first & left_mask) | (destination[destination_index] & !left_mask);
        destination_index += 1;
    }

    while count != 0 {
        let high = bits << left_shift;
        bits = u16::from(source[source_index]);
        source_index += 1;
        destination[destination_index] = (high | (bits >> right_shift)) as u8;
        destination_index += 1;
        count -= 1;
    }

    if right_mask != 0 {
        let mut last = bits << left_shift;
        if (u16::from(right_mask) << right_shift) & 0xff != 0 {
            bits = u16::from(*source.get(source_index).ok_or(BadRange)?);
            last |= bits >> right_shift;
        }
        let last = last as u8;
        destination[destination_index] =
            (last & right_mask) | (destination[destination_index] & !right_mask);
    }
    Ok(())
}

/// The bytes of a byte-sized binary, copied to an aligned buffer when the binary starts
/// inside a byte; `None` for a bitstring with tail bits or any other term.
// Port of erts/emulator/beam/erl_bits.h (erts_get_aligned_binary_bytes_extra), OTP-29.1.1.
pub fn with_aligned_bytes<R>(term: Term, f: impl FnOnce(&[u8]) -> R) -> Option<R> {
    let view = BinRef::try_from(term).ok()?;
    if let Some(bytes) = view.bytes() {
        return Some(f(bytes));
    }
    let bits = view.bit_len();
    if !bits.is_multiple_of(8) {
        return None;
    }
    let mut copy = vec![0u8; bits / 8];
    copy_bitstring_range(term, 0, &mut copy, bits).ok()?;
    Some(f(&copy))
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
