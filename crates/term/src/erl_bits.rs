//! Port of erts/emulator/beam/erl_bits.c and erl_bits.h, OTP-29.1.1.
use crate::erl_vm_h::allocation_oom;
use crate::raw::{self, BinRef, Uninit};
use crate::{HeapAlloc, RefcBinary, Term, TermBuilder, TermError};
use arinsal_alloc::typed::ErtsAlcType;

/// `heap_bits_size(num_bits)`.
// Port of erts/emulator/beam/erl_bits.h:160-161 (heap_bits_size), OTP-29.1.1.
#[inline(always)]
pub const fn heap_bits_size(num_bits: usize) -> usize {
    let num_bytes = num_bits.wrapping_add(7) >> 3;
    2 + ((num_bytes + 7) >> 3)
}

/// `erts_extracted_bitstring_size(size)`: the heap words `erts_build_sub_bitstring` uses for
/// `size` bits, a heap bitstring up to `ERL_ONHEAP_BITS_LIMIT`, else an `ErlSubBits`.
// Port of erts/emulator/beam/erl_bits.h:585-593 (erts_extracted_bitstring_size), OTP-29.1.1.
#[inline(always)]
pub fn erts_extracted_bitstring_size(size: usize) -> usize {
    if size <= 64 * 8 {
        heap_bits_size(size)
    } else {
        5
    }
}

impl<'a, H: HeapAlloc + ?Sized> TermBuilder<'a, H> {
    /// Build a byte-aligned binary.
    // Port of erts/emulator/beam/erl_bits.c:2874-2878 (`erts_new_binary_from_data`), OTP-29.1.1.
    pub fn binary(&mut self, bytes: &[u8]) -> Term {
        self.new_bitstring_from_data(bytes)
    }

    /// Allocate the final binary and copy in the payload. The size must fit in bits.
    // Port of erts/emulator/beam/erl_bits.c:2874-2878 (erts_new_binary_from_data), OTP-29.1.1.
    pub fn new_binary_from_data(&mut self, bytes: &[u8]) -> Term {
        self.new_bitstring_from_data(bytes)
    }

    // Port of erts/emulator/beam/erl_bits.c:2820-2858 (erts_new_bitstring_refc,
    // erts_new_bitstring_from_data), OTP-29.1.1.
    fn new_bitstring_from_data(&mut self, bytes: &[u8]) -> Term {
        debug_assert!(bytes.len() <= usize::MAX / 8);
        let bit_len = bytes.len() * 8;
        let (term, payload) = if bytes.len() <= 64 {
            let data_words = bytes.len().div_ceil(8);
            let hp = self.heap.alloc_halloc(2 + data_words);
            crate::raw::init_heap_bits(hp, bit_len);
            (Term::from_ptr(hp, 2), hp.wrapping_add(2) as usize)
        } else {
            let binary = RefcBinary::new_uninit(bytes.len());
            let payload = binary.as_ptr() as usize;
            (self.install_refc_binary(binary, bit_len), payload)
        };
        if !bytes.is_empty() {
            crate::raw::copy_to_binary_payload(payload, bytes);
        }
        term
    }

    /// Allocate a binary in its final heap or Binary storage before filling it.
    // Port of erts/emulator/beam/erl_bits.c:2841-2860 (erts_new_bitstring), OTP-29.1.1.
    pub fn binary_from_fn(&mut self, size: usize, fill: impl FnOnce(&mut [u8])) -> Term {
        let bit_len = size
            .checked_mul(8)
            .unwrap_or_else(|| arinsal_alloc::typed::erts_alloc_enomem(ErtsAlcType::BINARY, size));
        let mut binary = crate::raw::UninitBitstringWithAddress::allocate_bits(self.heap, bit_len);
        binary.with_bytes_mut(fill);
        binary.term()
    }

    /// Allocate a byte-aligned binary with capacity `size` and publish the callback's length.
    // Port of erts/emulator/beam/erl_bits.c:2881-2904 (`erts_shrink_binary_term`), OTP-29.1.1.
    pub fn binary_from_fn_with_len(
        &mut self,
        size: usize,
        fill: impl FnOnce(&mut [u8]) -> Result<usize, TermError>,
    ) -> Result<Term, TermError> {
        let bit_len = size.checked_mul(8).ok_or(TermError::SystemLimit)?;
        if size <= 64 {
            return self.heap_bitstring_with_data_len(bit_len, false, |destination| {
                fill(destination)?
                    .checked_mul(8)
                    .ok_or(TermError::SystemLimit)
            });
        }
        let mut binary = RefcBinary::new_uninit(size);
        let written = fill(binary.bytes_mut_unique().ok_or(TermError::BadArg)?)?;
        if written > size {
            return Err(TermError::BadArg);
        }
        Ok(self.install_refc_binary(
            binary,
            written.checked_mul(8).ok_or(TermError::SystemLimit)?,
        ))
    }
    /// Build a bitstring with high bits significant in its final byte.
    pub fn bitstring(&mut self, bytes: &[u8], bit_len: usize) -> Term {
        debug_assert!(bit_len <= bytes.len().saturating_mul(8));
        let count = bit_len.div_ceil(8);
        if count <= 64 {
            // Port of erts/emulator/beam/erl_bits.c (erts_new_bitstring), OTP-29.1.1.
            let (term, payload) = self.bitstring_with_address(bit_len);
            if count > 0 {
                let mut data = [0u8; 64];
                data[..count].copy_from_slice(&bytes[..count]);
                if !bit_len.is_multiple_of(8) {
                    data[count - 1] &= 0xff << (8 - bit_len % 8);
                }
                crate::raw::copy_to_binary_payload(payload, &data[..count]);
            }
            return term;
        }
        // Port of erts/emulator/beam/external.c (`dec_term`, BINARY_EXT / BIT_BINARY_EXT),
        // OTP-29.1.1: allocate the final refc binary and copy the payload once.
        let mut binary = RefcBinary::new_uninit(count);
        let data = binary
            .bytes_mut_unique()
            .expect("a fresh Binary has one owner");
        data.copy_from_slice(&bytes[..count]);
        if !bit_len.is_multiple_of(8)
            && let Some(last) = data.last_mut()
        {
            *last &= 0xff << (8 - bit_len % 8);
        }
        self.install_refc_binary(binary, bit_len)
    }

    /// Allocate the final bitstring and return its payload address for a native writer.
    ///
    /// The returned address remains valid while the term is rooted and the heap is not moved.
    // Port of erts/emulator/beam/erl_bits.c (`erts_new_bitstring`), OTP-29.1.1.
    #[inline]
    pub fn bitstring_with_address(&mut self, bit_len: usize) -> (Term, usize) {
        let count = bit_len.div_ceil(8);
        if count <= 64 {
            let hp = self.heap.alloc_halloc(heap_bits_size(bit_len));
            crate::raw::init_heap_bits(hp, bit_len);
            return (Term::from_ptr(hp, 2), hp.wrapping_add(2) as usize);
        }
        let binary = RefcBinary::new_uninit(count);
        let address = binary.as_ptr() as usize;
        let term = self.install_refc_binary(binary, bit_len);
        (term, address)
    }

    /// A sub-binary of `len` bytes at `offset` of a refc binary the caller keeps, as the
    /// driver delivers a slice of its input buffer without copying it
    /// (`driver_deliver_term` with `ERL_DRV_BINARY`, io.c).
    pub fn refc_slice(&mut self, binary: &RefcBinary, offset: usize, len: usize) -> Term {
        debug_assert!(
            offset
                .checked_add(len)
                .is_some_and(|end| end <= binary.len())
        );
        self.refc_bits(binary, offset * 8, len * 8)
    }

    /// `erts_refc_inc(&bin->intern.refc, 1)` then `erts_wrap_refc_bitstring(.., bin, data,
    /// offset, size)`: a bitstring of `bit_len` bits at bit `start_bit` of `binary`, the term
    /// holding one more reference to it.
    // Port of erts/emulator/beam/erl_bits.c (erts_wrap_refc_bitstring), OTP-29.1.1.
    pub fn refc_bits(&mut self, binary: &RefcBinary, start_bit: usize, bit_len: usize) -> Term {
        debug_assert!(
            start_bit
                .checked_add(bit_len)
                .is_some_and(|end| end <= binary.len() * 8)
        );
        self.wrap_refc_bitstring(binary.share(), binary.as_ptr(), start_bit, bit_len)
    }

    /// Wrap a filled refc binary in its heap term: the `erts_build_proc_bin` step after
    /// `erts_bin_nrml_alloc` and the payload writes.
    pub fn refc_binary(&mut self, binary: RefcBinary, bit_len: usize) -> Term {
        debug_assert!(bit_len <= binary.len() * 8);
        self.install_refc_binary(binary, bit_len)
    }

    /// `erts_wrap_refc_bitstring`: a bitstring of `size` bits at bit `offset` of `bytes`, which
    /// the Binary `owner` keeps alive; the term's BinRef takes over that reference. `bytes` is
    /// the Binary's own payload, or for a magic Binary (`enif_make_resource_binary`) memory its
    /// resource keeps alive. Always off-heap, whatever the size.
    // Port of erts/emulator/beam/erl_bits.c (erts_wrap_refc_bitstring), OTP-29.1.1.
    pub fn wrap_refc_bitstring(
        &mut self,
        owner: arinsal_alloc::raw::OwnedBinaryRef,
        bytes: *const u8,
        offset: usize,
        size: usize,
    ) -> Term {
        // The overhead is the allocated size of the Binary (`bin->orig_size`).
        let size_words = (owner.capacity().expect("live Binary") / 8) as u64;
        self.install_refc_owner(owner, bytes, size_words, offset, size)
    }

    fn install_refc_binary(&mut self, binary: RefcBinary, bit_len: usize) -> Term {
        let bytes = binary.as_ptr();
        let size_words = (binary.len() / 8) as u64;
        self.install_refc_owner(binary.into_reference(), bytes, size_words, 0, bit_len)
    }

    // Port of erts/emulator/beam/erl_bits.c (erts_wrap_refc_bitstring) and erl_bits.h
    // (erl_sub_bits_init: an unaligned base is rounded down and the start shifted), OTP-29.1.1.
    fn install_refc_owner(
        &mut self,
        binary_owner: arinsal_alloc::raw::OwnedBinaryRef,
        bytes: *const u8,
        size_words: u64,
        start_bit: usize,
        bit_len: usize,
    ) -> Term {
        // erts_term_to_binary_int reserves the BinRef with HAlloc before
        // erts_wrap_refc_bitstring; the heap-fragment path is needed when young space is full.
        let ref_ptr = self.heap.alloc_halloc(8);
        let sub = Uninit::from_allocation(self.heap, ref_ptr, 8).wrap_refc_bitstring_at(
            binary_owner.view(),
            bytes,
            start_bit,
            bit_len,
        );
        self.heap
            .link_bin_ref(ref_ptr, false, size_words, Some(binary_owner));
        sub
    }

    /// Build an on-heap bitstring by copying two byte ranges directly into its payload.
    ///
    /// The 64-byte bound matches `ERL_ONHEAP_BINARY_LIMIT`; larger bitstrings use the
    /// reference-counted path. Port of erts/emulator/beam/jit/arm/instr_bs.cpp:1882 and
    /// erts/emulator/beam/jit/beam_jit_common.cpp:816-849, OTP-29.1.1.
    pub fn heap_bitstring_from_parts(
        &mut self,
        prefix: &[u8],
        suffix: &[u8],
        bit_len: usize,
    ) -> Result<Term, TermError> {
        let available = prefix.len().saturating_add(suffix.len());
        if bit_len > available.saturating_mul(8) {
            return Err(TermError::BadArg);
        }
        let count = bit_len.div_ceil(8);
        if count > 64 {
            return Err(TermError::SystemLimit);
        }
        let prefix_count = prefix.len().min(count);
        let suffix_count = count - prefix_count;
        self.heap_bitstring_with_data(bit_len, false, |destination| {
            destination[..prefix_count].copy_from_slice(&prefix[..prefix_count]);
            destination[prefix_count..count].copy_from_slice(&suffix[..suffix_count]);
        })
    }

    /// Copy a bit range directly into an on-heap bitstring.
    ///
    /// Port of erts/emulator/beam/erl_bits.c:2641-2673 (`erts_build_sub_bitstring`) and
    /// erts/emulator/beam/erl_bits.h:541 (`copy_binary_to_buffer`), OTP-29.1.1.
    pub fn heap_bitstring_from_range(
        &mut self,
        source: &[u8],
        source_offset: usize,
        bit_len: usize,
    ) -> Result<Term, TermError> {
        self.heap_bitstring_from_range_with_fragment(source, source_offset, bit_len, false)
    }

    fn heap_bitstring_from_range_with_fragment(
        &mut self,
        source: &[u8],
        source_offset: usize,
        bit_len: usize,
        fragment_only: bool,
    ) -> Result<Term, TermError> {
        if source_offset
            .checked_add(bit_len)
            .is_none_or(|end| end > source.len().saturating_mul(8))
        {
            return Err(TermError::BadArg);
        }
        if bit_len.div_ceil(8) > 64 {
            return Err(TermError::SystemLimit);
        }
        let words = heap_bits_size(bit_len);
        let hp = if fragment_only {
            self.heap
                .alloc_fragment_only(words)
                .unwrap_or_else(|| allocation_oom(words, 512))
        } else {
            self.heap.alloc_halloc(words)
        };
        Ok(
            Uninit::from_allocation(self.heap, hp, words).write_heap_bitstring(
                source,
                source_offset,
                bit_len,
            ),
        )
    }

    /// Build a BIF sub-bitstring, copying results within the on-heap limit.
    ///
    /// Port of erts/emulator/beam/erl_bits.c:2620-2654
    /// (`erts_build_sub_bitstring`), OTP-29.1.1.
    pub fn sub_binary_bif(
        &mut self,
        original: Term,
        start: usize,
        bit_len: usize,
    ) -> Result<Term, TermError> {
        let view = BinRef::try_from(original).map_err(|_| TermError::BadArg)?;
        if !view.bit_len().is_multiple_of(8) {
            return Err(TermError::BadArg);
        }
        self.sub_binary_inner(view, start, bit_len, true, true)
    }

    fn heap_bitstring_with_data(
        &mut self,
        bit_len: usize,
        fragment_only: bool,
        fill: impl FnOnce(&mut [u8]),
    ) -> Result<Term, TermError> {
        self.heap_bitstring_with_data_len(bit_len, fragment_only, |destination| {
            fill(destination);
            Ok(bit_len)
        })
    }

    fn heap_bitstring_with_data_len(
        &mut self,
        bit_len: usize,
        fragment_only: bool,
        fill: impl FnOnce(&mut [u8]) -> Result<usize, TermError>,
    ) -> Result<Term, TermError> {
        let words = heap_bits_size(bit_len);
        let p = if fragment_only {
            self.heap
                .alloc_fragment_only(words)
                .unwrap_or_else(|| allocation_oom(words, 512))
        } else {
            // Port of erts/emulator/beam/erl_bits.c (erts_new_bitstring_refc), OTP-29.1.1.
            self.heap.alloc_halloc(words)
        };
        Uninit::from_allocation(self.heap, p, words).fill_heap_bits(bit_len, fill)
    }
    /// Create a slice of a bitstring, retaining the original owner.
    pub fn sub_binary(
        &mut self,
        original: Term,
        start: usize,
        bit_len: usize,
    ) -> Result<Term, TermError> {
        // The callers retaining a Binary share its backing storage with the returned slice.
        crate::bits::writable_finalize(original);
        let view = BinRef::try_from(original).map_err(|_| TermError::BadArg)?;
        self.sub_binary_inner(view, start, bit_len, false, false)
    }

    /// Port of erts/emulator/beam/erl_bits.c:2635 (`erts_build_sub_bitstring`), OTP-29.1.1:
    /// extract an on-heap bitstring when `bit_len <= ERL_ONHEAP_BITS_LIMIT`.
    pub fn extracted_sub_binary(
        &mut self,
        original: Term,
        start: usize,
        bit_len: usize,
    ) -> Result<Term, TermError> {
        let view = BinRef::try_from(original).map_err(|_| TermError::BadArg)?;
        self.sub_binary_inner(view, start, bit_len, true, false)
    }

    fn sub_binary_inner(
        &mut self,
        view: BinRef<'_>,
        start: usize,
        bit_len: usize,
        copy_small: bool,
        fragment_only: bool,
    ) -> Result<Term, TermError> {
        if start
            .checked_add(bit_len)
            .is_none_or(|end| end > view.bit_len())
        {
            return Err(TermError::BadArg);
        }
        let owner = view.original_bin_ref();
        if (copy_small || owner.is_none()) && bit_len.div_ceil(8) <= 64 {
            let source_offset = view
                .start_bit()
                .checked_add(start)
                .ok_or(TermError::BadArg)?;
            return self.heap_bitstring_from_range_with_fragment(
                view.window(),
                source_offset,
                bit_len,
                fragment_only,
            );
        }
        let owner = owner.ok_or(TermError::BadArg)?;
        let words = 5;
        let p = if fragment_only {
            self.heap
                .alloc_fragment_only(words)
                .unwrap_or_else(|| allocation_oom(words, 512))
        } else {
            self.heap.alloc_halloc(words)
        };
        let absolute = view.start_bit() + start;
        Ok(
            Uninit::from_allocation(self.heap, p, words).build_refc_sub_bitstring(
                owner,
                view.window().as_ptr(),
                absolute,
                bit_len,
            ),
        )
    }
}

/// The range does not fit the bitstring or the output.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct BadRange;

/// `bitstring_size`: the bit length of a bitstring term, `None` for any other term.
// Port of erts/emulator/beam/erl_bits.h (bitstring_size), OTP-29.1.1.
#[inline]
pub fn bitstring_bit_len(term: Term) -> Option<usize> {
    raw::bitstring_extent(term).map(|(_, size)| size)
}

/// Run a read-only operation while a bitstring's bytes remain borrowed.
// Port of erts/emulator/beam/erl_bits.h (`ERTS_GET_BINARY_BYTES`), OTP-29.1.1.
pub fn with_binary_bytes<R>(term: Term, body: impl for<'h> FnOnce(BinRef<'h>) -> R) -> Option<R> {
    Some(body(BinRef::try_from(term).ok()?))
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
    destination_start
        .checked_add(bit_count)
        .filter(|&end| end <= destination_bits)
        .ok_or(BadRange)?;
    if bit_count == 0 {
        return Ok(());
    }
    source_start
        .checked_add(bit_count)
        .filter(|&end| end.div_ceil(8) <= source.len())
        .ok_or(BadRange)?;
    if (destination_start | source_start | bit_count).is_multiple_of(8) {
        let byte_count = bit_count / 8;
        let source_byte = source_start / 8;
        let destination_byte = destination_start / 8;
        destination[destination_byte..destination_byte + byte_count]
            .copy_from_slice(&source[source_byte..source_byte + byte_count]);
    } else {
        raw::copy_bits_fwd(
            destination,
            destination_start,
            source,
            source_start,
            bit_count,
        );
    }
    Ok(())
}

/// The bytes of a byte-sized binary, copied to an aligned buffer when the binary starts
/// inside a byte; `None` for a bitstring with tail bits or any other term.
// Port of erts/emulator/beam/erl_bits.h (erts_get_aligned_binary_bytes_extra), OTP-29.1.1.
#[inline]
pub fn with_aligned_bytes<R>(term: Term, f: impl FnOnce(&[u8]) -> R) -> Option<R> {
    raw::erts_get_aligned_binary_bytes(term, f)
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
