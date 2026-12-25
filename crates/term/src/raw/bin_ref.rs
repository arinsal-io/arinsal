//! The `BinRef` view of a reference-counted or sub-binary bitstring and `erts_bin_bytes_to_list`.
//!
//! Port of erts/emulator/beam/erl_bits.h (`ErlSubBits`), erl_term.h and binary.c
//! (`erts_bin_bytes_to_list`), OTP-29.1.1.

use super::bitstring::erts_bin_ref_orig_size;
use super::boxed::{boxed_header, boxed_word};
use super::{WrongShape, read_tagged, write_tagged};
use crate::{BIN_REF, HEAP_BITS, SUB_BITS, Term};
use std::marker::PhantomData;
use std::ptr::NonNull;

pub(super) const HEADER_SUB_BITS: u64 = (4 << 6) | SUB_BITS;

pub(super) const HEADER_BIN_REF: u64 = (2 << 6) | BIN_REF;

/// A bit string (heap binary, refc binary reference or sub-binary) with its byte window.
///
/// Port of erts/emulator/beam/erl_bits.h (`ERTS_GET_BITSTRING_REF`), OTP-29.1.1.
#[derive(Clone, Copy)]
pub struct BinRef<'h> {
    pub(super) base: usize,
    pub(super) start_bit: usize,
    pub(super) bit_len: usize,
    /// `ErlSubBits.orig`, or `THE_NON_VALUE` for HeapBits.
    pub(super) original: Term,
    heap: PhantomData<&'h [u8]>,
}

impl TryFrom<Term> for BinRef<'_> {
    type Error = WrongShape;

    /// `is_bitstring(term)`.
    #[inline(always)]
    fn try_from(term: Term) -> Result<Self, WrongShape> {
        let header = boxed_header(term).ok_or(WrongShape)?;
        if header & crate::BITSTRING_TAG_MASK != HEAP_BITS {
            return Err(WrongShape);
        }
        Ok(BinRef::from_header(term, header))
    }
}

impl<'h> BinRef<'h> {
    /// `ERTS_GET_BITSTRING_REF` after the caller has dispatched on the bitstring header.
    // Port of erts/emulator/beam/erl_bits.h (ERTS_GET_BITSTRING_REF), OTP-29.1.1.
    #[inline(always)]
    pub(crate) fn from_header(term: Term, header: u64) -> Self {
        debug_assert_eq!(term.0 & 3, 2);
        debug_assert!(matches!(header & 63, HEAP_BITS | SUB_BITS));
        if header == HEADER_SUB_BITS {
            let original = Term(boxed_word(term, 4));
            let flags = boxed_word(term, 1);
            let base = if flags & crate::bits::SUB_BITS_VOLATILE == 0 {
                flags & !3
            } else {
                std::hint::cold_path();
                debug_assert_eq!(boxed_word(original, 0), HEADER_BIN_REF);
                let binary = boxed_word(original, 1);
                let base = binary + (crate::bits::BINARY_HEADER_WORDS * size_of::<u64>()) as u64;
                if read_tagged(binary, 0) & crate::bits::BINARY_FLAG_WRITABLE == 0 {
                    write_tagged(term.0, 8 - 2, base);
                }
                base
            };
            let start_bit = usize::try_from(boxed_word(term, 2)).unwrap();
            let end = usize::try_from(boxed_word(term, 3)).unwrap();
            Self {
                base: usize::try_from(base).unwrap(),
                start_bit,
                bit_len: end - start_bit,
                original,
                heap: PhantomData,
            }
        } else {
            Self {
                base: usize::try_from(term.0)
                    .unwrap()
                    .wrapping_add(2 * size_of::<u64>() - 2),
                start_bit: 0,
                bit_len: usize::try_from(boxed_word(term, 1)).unwrap(),
                original: Term::NON_VALUE,
                heap: PhantomData,
            }
        }
    }

    /// Resolve `Ref` only for callers of `ERTS_GET_BITSTRING_REF` that use it.
    #[inline(always)]
    pub(super) fn bin_ref(self) -> *const u64 {
        if self.original.is_non_value() || boxed_word(self.original, 0) != HEADER_BIN_REF {
            std::ptr::null()
        } else {
            self.original.0.wrapping_sub(2) as *const u64
        }
    }

    /// Whether `ERTS_GET_BITSTRING_REF` returns a non-null `Ref`.
    #[inline(always)]
    pub fn is_off_heap(self) -> bool {
        !self.bin_ref().is_null()
    }

    /// `br->val` while the source term keeps the off-heap binary live.
    // Port of erts/emulator/beam/erl_nif.c (marshal_iovec_binary), OTP-29.1.1.
    #[inline(always)]
    pub fn binary_ptr(self) -> Option<NonNull<u64>> {
        let br = NonNull::new(self.bin_ref().cast_mut())?;
        NonNull::new(read_tagged(br.as_ptr() as u64, 8) as *mut u64)
    }

    /// The boxed `BinRef` named by `ErlSubBits.orig`, retaining its pointer tags.
    // Port of erts/emulator/beam/erl_bits.h (ERTS_GET_BITSTRING_REF), OTP-29.1.1.
    #[inline]
    pub(crate) fn original_bin_ref(self) -> Option<Term> {
        (!self.bin_ref().is_null()).then_some(self.original)
    }

    /// Size in bits.
    #[inline(always)]
    pub fn bit_len(self) -> usize {
        self.bit_len
    }

    /// The size `binary:referenced_byte_size/1` reports: the owner's `orig_size` for an off-heap
    /// binary, else `BYTE_SIZE` (floor) of the bit size.
    pub fn referenced_byte_size(self) -> usize {
        let br = self.bin_ref();
        if br.is_null() {
            self.bit_len / 8
        } else {
            erts_bin_ref_orig_size(br)
        }
    }

    /// Retain the `Binary` named by `br->val` for the caller.
    // Port of erts/emulator/beam/erl_nif.c (marshal_iovec_binary), OTP-29.1.1.
    #[inline]
    pub fn retain_owner(self) -> Option<crate::bits::BinaryOwner> {
        let binary = self.binary_ptr()?;
        // SAFETY: the source heap owns this BinRef and keeps its Binary live while taking a count.
        Some(unsafe { arinsal_alloc::raw::OwnedBinaryRef::inc_from_header(binary.as_ptr()) })
    }

    /// Borrow the magic Binary addressed by `br->val`, when it represents a NIF resource.
    // Port of erts/emulator/beam/erl_nif.c (enif_get_resource), OTP-29.1.1.
    #[inline]
    pub(crate) fn magic_binary(self) -> Option<&'h crate::MagicRef> {
        let br = self.bin_ref();
        if br.is_null() {
            return None;
        }
        let binary = read_tagged(br as u64, 8);
        if read_tagged(binary, 0) & arinsal_alloc::typed::BIN_FLAG_MAGIC == 0 {
            return None;
        }
        // SAFETY: the source heap owns the BinRef; the Binary's flag identifies its magic layout.
        Some(unsafe { &*(binary as *const crate::MagicRef) })
    }

    /// Offset of the first bit inside the backing bytes.
    #[inline(always)]
    pub fn start_bit(self) -> usize {
        self.start_bit
    }

    /// The whole backing byte window of the binary.
    #[inline(always)]
    pub fn window(self) -> &'h [u8] {
        // SAFETY: the live Binary or HeapBits owns every byte through the end bit. The
        // view keeps its live-storage contract and excludes append while borrowing bytes.
        unsafe {
            std::slice::from_raw_parts(
                self.base as *const u8,
                (self.start_bit + self.bit_len).div_ceil(8),
            )
        }
    }

    /// Byte window starting at `BYTE_OFFSET(start)` and the residual `BIT_OFFSET(start)`.
    #[inline(always)]
    pub(crate) fn byte_window(self) -> (&'h [u8], usize) {
        let bit_offset = self.start_bit % 8;
        let base = self.base.wrapping_add(self.start_bit / 8) as *const u8;
        // SAFETY: BYTE_OFFSET advances within the live storage through the bitstring end.
        let bytes =
            unsafe { std::slice::from_raw_parts(base, (bit_offset + self.bit_len).div_ceil(8)) };
        (bytes, bit_offset)
    }

    /// The payload bytes when the binary is byte aligned and a whole number of bytes.
    #[inline(always)]
    pub fn bytes(self) -> Option<&'h [u8]> {
        if !self.start_bit.is_multiple_of(8) || !self.bit_len.is_multiple_of(8) {
            return None;
        }
        Some(self.byte_window().0)
    }
}

/// Unaligned tail of `erts_bin_bytes_to_list` when `bitoffs != 0`.
// Port of erts/emulator/beam/binary.c:65-76 (`erts_bin_bytes_to_list`), OTP-29.1.1.
#[cold]
#[inline(never)]
fn erts_bin_bytes_to_list_unaligned(
    mut previous: Term,
    hp: usize,
    bytes: usize,
    mut size: usize,
    bitoffs: usize,
) -> Term {
    let mut hp = hp as *mut [u64; 2];
    let bytes = bytes as *const u8;
    // SAFETY: the unaligned source provides the extra byte at `bytes[size]`.
    let mut next = unsafe { *bytes.wrapping_add(size) };
    while size != 0 {
        let present = next;
        size -= 1;
        // SAFETY: `size` indexes the remaining readable bytes.
        next = unsafe { *bytes.wrapping_add(size) };
        let byte = ((u32::from(present) >> (8 - bitoffs)) | (u32::from(next) << bitoffs)) & 255;
        let car = u64::from((byte << 4) | 0x0f);
        // SAFETY: the caller reserved one writable cons per byte.
        unsafe { hp.write([car, previous.bits()]) };
        // `make_list(hp) = (Uint)hp + TAG_PRIMARY_LIST` (erl_term.h:219).
        previous = Term((hp as u64).wrapping_add(1));
        hp = hp.wrapping_add(1);
    }
    previous
}

/// Port of erts/emulator/beam/binary.c:58-77 (`erts_bin_bytes_to_list`), OTP-29.1.1.
///
/// `bytes` is the address of the first byte of the extracted range (`base` after
/// `BYTE_OFFSET`). When `bitoffs != 0` the caller must keep `bytes[size]` readable.
/// `hp` is the address of `2 * size` heap words.
#[inline(never)]
pub fn erts_bin_bytes_to_list(
    mut previous: Term,
    hp: usize,
    bytes: usize,
    mut size: usize,
    bitoffs: usize,
) -> Term {
    if bitoffs != 0 {
        return erts_bin_bytes_to_list_unaligned(previous, hp, bytes, size, bitoffs);
    }
    let mut hp = hp as *mut [u64; 2];
    let bytes = bytes as *const u8;
    while size != 0 {
        size -= 1;
        // SAFETY: `size` indexes the remaining readable bytes.
        let byte = unsafe { *bytes.wrapping_add(size) };
        let car = u64::from((u32::from(byte) << 4) | 0x0f);
        // SAFETY: the caller reserved one writable cons per byte.
        unsafe { hp.write([car, previous.bits()]) };
        // `make_list(hp) = (Uint)hp + TAG_PRIMARY_LIST` (erl_term.h:219).
        previous = Term((hp as u64).wrapping_add(1));
        hp = hp.wrapping_add(1);
    }
    previous
}
