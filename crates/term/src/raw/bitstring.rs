//! Bitstring helpers on terms: extent, `BitstringRef`, pinned bitstrings, sub-bitstring construction and payload access.
//!
//! Port of erts/emulator/beam/erl_bits.c (`erts_build_sub_bitstring`, `erts_wrap_refc_bitstring`),
//! erl_bits.h (`ErlSubBits`) and binary.c, OTP-29.1.1.

use super::bin_ref::BinRef;
use super::bin_ref::HEADER_BIN_REF;
use super::bin_ref::HEADER_SUB_BITS;
use super::boxed::boxed_header;
use super::boxed::boxed_word;
use super::erl_bits;
use super::iolist_binary::erts_pin_writable_binary;
use super::{load, read_tagged, store_at};
use crate::{BIN_REF, HEAP_BITS, SUB_BITS, Term};
use std::ptr::NonNull;

/// `br->val` of an off-heap bitstring: the address of its `Binary`, read without taking a
/// count; `None` for a heap bitstring (erts: `br == NULL`). The term keeps the `Binary` alive,
/// so the address may be used only while the term is live, or after an own count was taken.
// Port of erts/emulator/beam/erl_bits.h (ERTS_GET_BITSTRING_REF / ERTS_PIN_BITSTRING:
// `br->val`), OTP-29.1.1.
#[inline]
pub fn bitstring_br_val(term: Term) -> Option<NonNull<u64>> {
    if term.header()? & 63 != SUB_BITS {
        return None;
    }
    let original = Term(boxed_word(term, 4));
    if original.header()? & 63 != BIN_REF {
        return None;
    }
    NonNull::new(boxed_word(original, 1) as *mut u64)
}

/// Borrow `br->val` from the live bitstring after `ERTS_PIN_BITSTRING`.
// Port of erts/emulator/beam/erl_bits.h (ERTS_PIN_BITSTRING: `br->val`), OTP-29.1.1.
pub fn pinned_bitstring_binary(term: &Term) -> Option<arinsal_alloc::raw::BinaryView<'_>> {
    let binary = bitstring_br_val(*term)?;
    // SAFETY: the running process's pinned bitstring holds the BinRef's count and
    // pinning prevents reallocating its Binary while used.
    Some(unsafe { arinsal_alloc::raw::BinaryView::from_header(binary.as_ptr()) })
}

/// `(start_bit, bit_len)` of a bitstring term without resolving its owner: the start is the
/// absolute bit offset in the owner's address space, which equals the window offset modulo 8.
// Port of erts/emulator/beam/erl_bits.h (ERTS_GET_BITSTRING offset and size), OTP-29.1.1.
#[inline(always)]
pub fn bitstring_extent(term: Term) -> Option<(usize, usize)> {
    match boxed_header(term)? & 63 {
        crate::HEAP_BITS => Some((0, usize::try_from(read_tagged(term.0, 8 - 2)).unwrap())),
        crate::SUB_BITS => {
            let start = usize::try_from(read_tagged(term.0, 16 - 2)).unwrap();
            let end = usize::try_from(read_tagged(term.0, 24 - 2)).unwrap();
            Some((start, end - start))
        }
        _ => None,
    }
}

/// `is_bitstring(term)` followed by `ERTS_GET_BITSTRING(term, base, offset, size)`: the base
/// byte pointer of the bitstring's storage, its bit offset from `base` and its bit size.
/// A volatile base is followed through its `BinRef` and cached once the binary stops being
/// writable.
///
/// Contract: `term` is a live Erlang value; a volatile bitstring belongs to the running
/// process. The returned `base` stays valid while the term's heap and owner stay live and no
/// writable append runs on that owner.
// Port of erts/emulator/beam/erl_term.h (is_bitstring) and erl_bits.h:359-372
// (ERTS_GET_BITSTRING: ERTS_GET_BITSTRING_REF with unused ref outputs), OTP-29.1.1.
#[inline(always)]
pub fn erts_get_bitstring(term: Term) -> Option<(*const u8, usize, usize)> {
    let view = BinRef::try_from(term).ok()?;
    Some((view.base as *const u8, view.start_bit(), view.bit_len()))
}

/// The outputs of `ERTS_GET_BITSTRING_REF(Bin, RefFlags, Ref, Base, Offset, Size)`.
#[derive(Clone, Copy, Debug)]
pub struct BitstringRef {
    /// `RefFlags`: the primary-tag bits of `ErlSubBits.orig`, 0 for a heap bitstring.
    pub br_flags: u64,
    /// `Ref`: the `BinRef` object the bitstring refers to, null when it has none.
    pub br: *const u64,
    /// `Base`: the first byte of the storage `offset` counts from.
    pub base: *const u8,
    /// `Offset`: the bit offset of the bitstring from `base`.
    pub offset: usize,
    /// `Size`: the bit size.
    pub size: usize,
}

/// `is_bitstring(term)` followed by `ERTS_GET_BITSTRING_REF`: the storage of a bitstring and
/// the `BinRef` that owns it, if any.
///
/// Contract: as [`erts_get_bitstring`].
// Port of erts/emulator/beam/erl_term.h (is_bitstring) and erl_bits.h:376-410
// (ERTS_GET_BITSTRING_REF), OTP-29.1.1.
#[inline(always)]
pub fn erts_get_bitstring_ref(term: Term) -> Option<BitstringRef> {
    BinRef::try_from(term).ok().map(bitstring_ref)
}

/// Read ERTS_GET_BITSTRING_REF after the caller has checked the bitstring header.
///
/// # Safety
/// The term and its header must be a live bitstring, with the same ownership as
/// [erts_get_bitstring].
// Port of erts/emulator/beam/erl_bits.h:376-410 (ERTS_GET_BITSTRING_REF), OTP-29.1.1.
#[inline(always)]
pub unsafe fn erts_get_bitstring_ref_from_header(term: Term, header: u64) -> BitstringRef {
    bitstring_ref(BinRef::from_header(term, header))
}

#[inline(always)]
fn bitstring_ref(view: BinRef<'_>) -> BitstringRef {
    BitstringRef {
        br_flags: view.original.0 & 3,
        br: view.bin_ref(),
        base: view.base as *const u8,
        offset: view.start_bit(),
        size: view.bit_len(),
    }
}

/// `(br->val)->orig_size`: the allocated size of the `Binary` a `BinRef` from
/// [`erts_get_bitstring_ref`] refers to.
///
/// Contract: `br` is the non-null `br` of a live bitstring's [`BitstringRef`].
// Port of erts/emulator/beam/erl_bif_binary.c (binary_referenced_byte_size_1) and
// erl_binary.h (BinRef.val, Binary.orig_size), OTP-29.1.1.
pub fn erts_bin_ref_orig_size(br: *const u64) -> usize {
    let val = usize::try_from(load(br as usize + size_of::<u64>())).unwrap();
    usize::try_from(load(val + 3 * size_of::<u64>())).unwrap()
}

// Port of erts/emulator/beam/erl_bits.c (erts_new_bitstring_refc), OTP-29.1.1.
#[inline(always)]
pub(crate) fn init_heap_bits(hp: *mut u64, size: usize) {
    let words = crate::heap_bits_size(size);
    store_at(hp, (((words - 1) as u64) << 6) | HEAP_BITS);
    store_at(hp.wrapping_add(1), size as u64);
}

/// Write `HEAP_BITSTRING(hp, data, offset, size)` into the caller's reserved words.
///
/// # Safety
/// `hp` must hold `heap_bits_size(size)` writable words disjoint from the source.
/// The source must contain the selected bit range.
// Port of erts/emulator/beam/erl_bits.h (HEAP_BITSTRING), OTP-29.1.1.
#[inline(always)]
pub unsafe fn write_heap_bitstring(
    hp: *mut u64,
    src: *const u8,
    offset: usize,
    size: usize,
) -> Term {
    debug_assert!(size <= 64 * 8);
    init_heap_bits(hp, size);
    // SAFETY: the two header words precede the reserved payload and the source is disjoint.
    unsafe {
        erl_bits::copy_binary_to_buffer_inner::<true>(
            hp.wrapping_add(2).cast(),
            0,
            src,
            offset,
            size,
        )
    };
    Term::from_ptr(hp, 2)
}

/// Advance the JIT heap cursor by one extracted bitstring.
///
/// # Safety
/// The cursor must have room for the extracted bitstring. The base and tagged BinRef must be
/// the outputs of `ERTS_GET_BITSTRING_REF` and remain live through initialization.
// Port of erts/emulator/beam/erl_bits.c (erts_build_sub_bitstring), OTP-29.1.1.
#[inline(always)]
pub unsafe fn erts_build_sub_bitstring(
    hp: &mut *mut u64,
    br_flags: u64,
    br: *const u64,
    base: *const u8,
    offset: usize,
    size: usize,
) -> Term {
    debug_assert!(size <= 64 * 8 || (!br.is_null() && br_flags & 3 == 2));
    let start = *hp;
    if size <= 64 * 8 {
        // SAFETY: the caller provides a reserved HeapBits block and a disjoint source range.
        let result = unsafe { write_heap_bitstring(start, base, offset, size) };
        *hp = start.wrapping_add(crate::heap_bits_size(size));
        result
    } else {
        // SAFETY: ERTS_GET_BITSTRING_REF resolved the live BinRef; word 1 is val.
        let binary = unsafe { br.wrapping_add(1).read() } as *const u64;
        // SAFETY: the BinRef keeps the Binary and its intern.flags live.
        let flags = unsafe { binary.read() };
        let flags = if flags & crate::bits::BINARY_FLAG_WRITABLE != 0 {
            crate::bits::SUB_BITS_VOLATILE
        } else {
            0
        };
        let result = erl_sub_bits_init(
            start,
            flags,
            Term(br as u64 | br_flags),
            base as usize,
            offset,
            size,
        );
        *hp = start.wrapping_add(5);
        result
    }
}

/// Test an Erlang term for a bitstring and extract its offsets, refreshing a volatile base
/// once its binary stops being writable.
///
/// # Safety
/// `term` must be a live Erlang value, and any volatile bitstring must belong to this process.
// Port of erts/emulator/beam/erl_term.h (is_bitstring) and erl_bits.h (ERTS_GET_BITSTRING),
// OTP-29.1.1.
#[inline(always)]
pub unsafe fn get_bitstring(term: Term) -> Option<(*const u8, usize, usize)> {
    // A live term cannot have the header tag, so bit 0 distinguishes boxed terms.
    if term.0 & 1 != 0 {
        return None;
    }
    let header = boxed_word(term, 0);
    if header & crate::BITSTRING_TAG_MASK != HEAP_BITS {
        return None;
    }
    let view = BinRef::from_header(term, header);
    Some((view.base as *const u8, view.start_bit(), view.bit_len()))
}

/// `is_byte(x)`: a small integer from zero through 255, tested in the tagged word.
// Port of erts/emulator/beam/erl_term.h:274 (`is_byte`), OTP-29.1.1.
#[inline(always)]
pub fn is_byte(term: Term) -> bool {
    term.0 & !0x0ff0 == 0x0f
}

/// Copy bytes into a newly allocated heap bitstring or refc binary.
///
/// Contract: `dst..dst + src.len()` is private writable payload storage, disjoint from
/// `src`. The process does not publish the term until the payload is initialized.
// Port of erts/emulator/beam/erl_bits.c (erts_new_bitstring_from_data), OTP-29.1.1.
// Port of erts/emulator/beam/external.c (dec_term, B2TDecodeBinary), OTP-29.1.1.
#[inline(always)]
pub fn copy_to_binary_payload(dst: usize, src: &[u8]) {
    // SAFETY: the caller owns the disjoint payload range.
    unsafe { std::ptr::copy_nonoverlapping(src.as_ptr(), dst as *mut u8, src.len()) }
}

/// `erts_atom_get_name`: the bytes of an atom's literal binary (`Atom.u.bin`), at most `len`.
///
/// `bin` is the global-literal binary of an atom, which is never freed or moved; `len` is the
/// atom's name length and is checked against the binary's own size, so a wrong length cannot
/// read outside it.
// Port of erts/emulator/beam/atom.c (erts_atom_get_name, ERTS_GET_BINARY_BYTES), OTP-29.1.1:
// a heap binary is read where it lies; a longer name sits in a refc binary.
#[inline(always)]
pub(crate) fn atom_literal_bytes(bin: Term, len: usize) -> &'static [u8] {
    if boxed_header(bin).is_some_and(|header| header & 63 == HEAP_BITS) {
        // Word one of a heap binary is its size in bits.
        let size = (read_tagged(bin.0, 6) / 8) as usize;
        debug_assert!(len <= size, "atom name longer than its literal");
        let len = len.min(size);
        // SAFETY: a heap binary holds `size` payload bytes from word two of the object (`bin`
        // is the object address plus tag two), and `len <= size`.
        return unsafe { std::slice::from_raw_parts(bin.0.wrapping_add(14) as *const u8, len) };
    }
    let bytes = BinRef::try_from(bin).ok().and_then(BinRef::bytes);
    debug_assert!(bytes.is_some_and(|bytes| bytes.len() == len));
    bytes.unwrap_or(&[])
}

/// The window `ERTS_PIN_BITSTRING` extracts from a bitstring term.
// Port of the output parameters of ERTS_PIN_BITSTRING in erts/emulator/beam/erl_bits.h,
// OTP-29.1.1.
#[derive(Clone, Copy)]
pub struct PinnedBitstring {
    /// `Base`: the address the bit offset counts from.
    pub base: u64,
    /// `Offset`: the first bit.
    pub offset: usize,
    /// `Size`: the number of bits.
    pub size: usize,
    /// `Ref | RefFlags` for an off-heap binary, or `THE_NON_VALUE`.
    pub(super) bin_ref: Term,
}

impl PinnedBitstring {
    /// Whether `ERTS_PIN_BITSTRING` found a `BinRef`.
    #[inline]
    pub fn is_off_heap(&self) -> bool {
        !self.bin_ref.is_non_value()
    }
}

/// `ERTS_PIN_BITSTRING(Bin, RefFlags, Ref, Base, Offset, Size)` of a live bitstring: extracts
/// the window and pins a writable binary in place.
// Port of erts/emulator/beam/erl_bits.h (ERTS_PIN_BITSTRING), OTP-29.1.1.
#[inline(always)]
pub fn erts_pin_bitstring(term: Term) -> PinnedBitstring {
    let header = read_tagged(term.0, -2);
    if header == HEADER_SUB_BITS {
        let original = Term(read_tagged(term.0, 32 - 2));
        let bin_ref = if read_tagged(original.0, -2) == HEADER_BIN_REF {
            let sub = term.0.wrapping_sub(2) as *mut u64;
            let bin_ref = original.0.wrapping_sub(2) as *mut u64;
            // SAFETY: SubBits and BinRef keep the Binary alive, under the current owner if writable.
            unsafe { erts_pin_writable_binary(sub, bin_ref) };
            original
        } else {
            Term::NON_VALUE
        };
        let start = usize::try_from(read_tagged(term.0, 16 - 2)).unwrap();
        PinnedBitstring {
            base: read_tagged(term.0, 8 - 2) & !3,
            offset: start,
            size: usize::try_from(read_tagged(term.0, 24 - 2)).unwrap() - start,
            bin_ref,
        }
    } else {
        debug_assert_eq!(header & 63, crate::HEAP_BITS);
        PinnedBitstring {
            base: term.0 + (16 - 2),
            offset: 0,
            size: usize::try_from(read_tagged(term.0, 8 - 2)).unwrap(),
            bin_ref: Term::NON_VALUE,
        }
    }
}

/// Retrieve the base and byte length of a binary being filled by a BIF.
///
/// # Safety
/// `term` must be the live heap or normal refc result from `erts_new_binary`.
// Port of erts/emulator/beam/erl_bits.h (ERTS_GET_BITSTRING), OTP-29.1.1.
#[inline]
pub unsafe fn binary_payload(term: Term) -> (usize, usize) {
    let header = read_tagged(term.0, -2);
    if header & 63 == HEAP_BITS {
        let size = read_tagged(term.0, 8 - 2);
        debug_assert_eq!(size & 7, 0);
        return (
            usize::try_from(term.0.wrapping_add(16 - 2)).unwrap(),
            usize::try_from(size / 8).unwrap(),
        );
    }
    debug_assert_eq!(header & 63, SUB_BITS);
    let base = read_tagged(term.0, 8 - 2);
    let start = read_tagged(term.0, 16 - 2);
    let end = read_tagged(term.0, 24 - 2);
    debug_assert_eq!(base & 3 | start | (end & 7), 0);
    (
        usize::try_from(base).unwrap(),
        usize::try_from(end / 8).unwrap(),
    )
}

/// Write `erts_wrap_refc_bitstring` into eight words produced by the caller's factory.
///
/// # Safety
/// `hp` is a private, live eight-word heap block. The caller must keep or transfer the
/// Binary reference for the lifetime of the resulting term.
// Port of erts/emulator/beam/erl_bits.c (erts_wrap_refc_bitstring), OTP-29.1.1.
#[inline]
pub unsafe fn wrap_refc_bitstring(
    hp: *mut u64,
    binary: arinsal_alloc::raw::BinaryView<'_>,
    base: usize,
    offset: usize,
    size: usize,
) -> Term {
    store_at(hp, HEADER_BIN_REF);
    store_at(hp.wrapping_add(1), binary.header_ptr() as u64);
    store_at(hp.wrapping_add(2), 0);
    let flags = if binary.has_flags(crate::bits::BINARY_FLAG_WRITABLE) {
        crate::bits::SUB_BITS_VOLATILE
    } else {
        0
    };
    erl_sub_bits_init(
        hp.wrapping_add(3),
        flags,
        Term::from_ptr(hp, 2),
        base,
        offset,
        size,
    )
}

// Port of erts/emulator/beam/erl_bits.h (erl_sub_bits_init), OTP-29.1.1.
#[inline]
pub(super) fn erl_sub_bits_init(
    hp: *mut u64,
    flags: u64,
    bin_ref: Term,
    base: usize,
    offset: usize,
    size: usize,
) -> Term {
    let start = (base & 3) * 8 + offset;
    store_at(hp, HEADER_SUB_BITS);
    store_at(hp.wrapping_add(2), start as u64);
    store_at(hp.wrapping_add(3), (start + size) as u64);
    store_at(hp.wrapping_add(1), (base & !3) as u64 | flags);
    store_at(hp.wrapping_add(4), bin_ref.bits());
    Term::from_ptr(hp, 2)
}
