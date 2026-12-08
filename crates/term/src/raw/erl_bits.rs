//! Port of erts/emulator/beam/erl_bits.c and erl_bits.h, OTP-29.1.1.

use crate::erl_bits::BadRange;
use arinsal_alloc::typed::{ErtsAlcType, erts_alloc_enomem, erts_alloc_fnf, erts_free};
use std::mem::MaybeUninit;
use std::ptr::NonNull;
use std::slice;

struct AlignedBinaryBytes(NonNull<u8>);

impl Drop for AlignedBinaryBytes {
    // Port of erts/emulator/beam/erl_bits.h:644 (erts_free_aligned_binary_bytes), OTP-29.1.1.
    fn drop(&mut self) {
        erts_free(ErtsAlcType::TMP, self.0);
    }
}

/// The bytes of a byte-sized bitstring passed to `body`: borrowed in place when the bitstring
/// starts on a byte boundary, else copied into a temporary `ERTS_ALC_T_TMP` block that is freed
/// after `body` (`erts_free_aligned_binary_bytes`). `None` for a bitstring with tail bits or
/// any other term.
///
/// Contract: `term` is a live Erlang value of the running process (a BIF argument or a term
/// reachable from one); its heap and off-heap owner stay live and no writable append runs on
/// that owner during `body`.
// Port of erts/emulator/beam/erl_bits.h:606 (erts_get_aligned_binary_bytes_extra) with
// extra = 0, OTP-29.1.1.
#[inline(always)]
pub(crate) fn erts_get_aligned_binary_bytes<R>(
    term: crate::Term,
    body: impl FnOnce(&[u8]) -> R,
) -> Option<R> {
    let (base, offset, size) = super::erts_get_bitstring(term)?;
    if !size.is_multiple_of(8) {
        return None;
    }
    if !offset.is_multiple_of(8) {
        std::hint::cold_path();
        // SAFETY: the contract above; the owner keeps bits `offset..offset + size` from `base`
        // live.
        let source = unsafe { slice::from_raw_parts(base, (offset + size).div_ceil(8)) };
        return Some(with_unaligned_binary_bytes(source, offset, size, body));
    }
    // SAFETY: the contract above; `&base[BYTE_OFFSET(offset)]` begins `size / 8` live bytes.
    Some(body(unsafe {
        slice::from_raw_parts(base.add(offset / 8), size / 8)
    }))
}

fn with_unaligned_binary_bytes<R>(
    source: &[u8],
    offset: usize,
    bits: usize,
    body: impl FnOnce(&[u8]) -> R,
) -> R {
    assert!(bits.is_multiple_of(8));
    let size = bits / 8;
    let block = AlignedBinaryBytes(
        erts_alloc_fnf(ErtsAlcType::TMP, size)
            .unwrap_or_else(|_| erts_alloc_enomem(ErtsAlcType::TMP, size)),
    );
    // SAFETY: the allocator returned a private block of exactly `size` uninitialized bytes.
    let destination = unsafe { slice::from_raw_parts_mut(block.0.as_ptr().cast(), size) };
    if bits != 0 {
        // SAFETY: with these byte-aligned destination endpoints the copy never reads its output.
        unsafe { erts_copy_bits_fwd(destination, 0, bits, source, offset, bits) }
            .expect("live bitstring contains the source range");
    }
    // SAFETY: the copy initialized all destination bytes and the block outlives the borrow.
    body(unsafe { slice::from_raw_parts(block.0.as_ptr(), size) })
}

/// Forward bit copy into initialized storage, preserving destination bits outside the range.
#[inline]
pub(crate) fn copy_bits_fwd(
    destination: &mut [u8],
    destination_start: usize,
    destination_end: usize,
    source: &[u8],
    source_start: usize,
    bit_count: usize,
) -> Result<(), BadRange> {
    // SAFETY: MaybeUninit<u8> has the same layout as u8. Every byte is initialized
    // for the masked reads, and the copier only ever writes initialized u8 values.
    unsafe {
        let destination = slice::from_raw_parts_mut(
            destination.as_mut_ptr().cast::<MaybeUninit<u8>>(),
            destination.len(),
        );
        erts_copy_bits_fwd(
            destination,
            destination_start,
            destination_end,
            source,
            source_start,
            bit_count,
        )
    }
}

/// Append bits to a destination whose initialized prefix ends at `destination_start`.
///
/// # Safety
/// The destination must be exclusively writable through the end of the range, its prefix
/// must be initialized, and the source and destination ranges must be disjoint.
// Port of erts/emulator/beam/erl_bits.h (copy_binary_to_buffer), OTP-29.1.1.
#[inline]
pub unsafe fn copy_binary_to_buffer(
    destination: *mut u8,
    destination_start: usize,
    source: &[u8],
    source_start: usize,
    bit_count: usize,
) {
    if bit_count == 0 {
        return;
    }
    let destination = destination.wrapping_add(destination_start / 8);
    if (destination_start | source_start | bit_count) & 7 == 0 {
        let source = &source[source_start / 8..][..bit_count / 8];
        // SAFETY: the caller provided a disjoint destination covering these whole bytes.
        unsafe { std::ptr::copy_nonoverlapping(source.as_ptr(), destination, source.len()) };
    } else {
        let start = destination_start % 8;
        let end = start + bit_count;
        // SAFETY: the caller provided exclusive access to every byte touched by this copy.
        let destination = unsafe {
            slice::from_raw_parts_mut(destination.cast::<MaybeUninit<u8>>(), end.div_ceil(8))
        };
        if !end.is_multiple_of(8) && (start == 0 || end >= 8) {
            // The final mask reads the old byte. Only a partial prefix byte has prior data.
            destination[end / 8].write(0);
        }
        // SAFETY: the prefix and any new partial end byte are initialized, as this copy needs.
        unsafe { erts_copy_bits_fwd(destination, start, end, source, source_start, bit_count) }
            .expect("live bitstring contains the source range");
    }
}

// Port of erts/emulator/beam/erl_bits.c:2389 (erts_copy_bits_fwd), OTP-29.1.1.
// The caller must initialize any destination byte whose bits are only partially overwritten.
unsafe fn erts_copy_bits_fwd(
    destination: &mut [MaybeUninit<u8>],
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

    // Masked writes are confined to the partial bytes initialized by the caller.
    let mask_bits = |destination: &mut MaybeUninit<u8>, bits: u8, mask: u8| {
        // SAFETY: the caller initialized the partially overwritten destination byte.
        let old = unsafe { destination.assume_init() };
        destination.write((bits & mask) | (old & !mask));
    };

    if destination_offset + bit_count < 8 {
        let mask = if left_mask & right_mask != 0 {
            left_mask & right_mask
        } else {
            left_mask | right_mask
        };
        let bits = if source_offset == destination_offset {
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
        mask_bits(&mut destination[destination_index], bits as u8, mask);
        return Ok(());
    }

    let mut count = if left_mask == 0 {
        bit_count >> 3
    } else {
        (bit_count - (8 - destination_offset)) >> 3
    };

    if source_offset == destination_offset {
        if left_mask != 0 {
            mask_bits(
                &mut destination[destination_index],
                source[source_index],
                left_mask,
            );
            destination_index += 1;
            source_index += 1;
        }
        let source_end = source_index + count;
        let destination_end = destination_index + count;
        destination[destination_index..destination_end]
            .write_copy_of_slice(&source[source_index..source_end]);
        if right_mask != 0 {
            mask_bits(
                &mut destination[destination_end],
                source[source_end],
                right_mask,
            );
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
        mask_bits(&mut destination[destination_index], first, left_mask);
        destination_index += 1;
    }

    while count != 0 {
        let high = bits << left_shift;
        bits = u16::from(source[source_index]);
        source_index += 1;
        destination[destination_index].write((high | (bits >> right_shift)) as u8);
        destination_index += 1;
        count -= 1;
    }

    if right_mask != 0 {
        let mut last = bits << left_shift;
        if (u16::from(right_mask) << right_shift) & 0xff != 0 {
            bits = u16::from(*source.get(source_index).ok_or(BadRange)?);
            last |= bits >> right_shift;
        }
        mask_bits(&mut destination[destination_index], last as u8, right_mask);
    }
    Ok(())
}
