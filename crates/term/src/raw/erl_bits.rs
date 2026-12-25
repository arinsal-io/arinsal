//! Port of erts/emulator/beam/erl_bits.c and erl_bits.h, OTP-29.1.1.

use super::{BinRef, boxed_word, erl_sub_bits_init, erts_pin_bitstring, heap_only_alloc, store_at};
use crate::bits::{
    BINARY_FLAG_ACTIVE_WRITER, BINARY_FLAG_WRITABLE, SUB_BITS_MUTABLE, SUB_BITS_VOLATILE,
    grow_proc_binary_size, is_match_context, sub_bits_flags,
};
use crate::{
    BIN_REF, BinaryOwner, HAllocReservation, HeapAlloc, SUB_BITS, Term, TermBuilder, TermError,
};
use arinsal_alloc::raw::BinaryView;
use arinsal_alloc::typed::{
    BIN_FLAG_MAGIC, BinaryBlock, ErtsAlcType, erts_alloc_enomem, erts_alloc_fnf, erts_free,
};
use std::mem::MaybeUninit;
use std::ptr::NonNull;
use std::slice;

/// Create a match context in the five heap words reserved by the caller.
///
/// # Safety
/// The caller owns the running process, published its heap top, and keeps `bin` live.
// Port of erts/emulator/beam/erl_bits.c:81-101 (erts_bs_start_match_3), OTP-29.1.1.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn erts_bs_start_match_3(p: *mut crate::NativeAbi, bin: Term) -> *mut u64 {
    // SAFETY: The caller owns MAIN and published HTOP after the BeamAsm heap test.
    let sb = unsafe { heap_only_alloc(&mut (*p).htop, 5) };
    let pinned = erts_pin_bitstring(bin);
    let orig = if pinned.is_off_heap() {
        pinned.bin_ref
    } else {
        bin
    };
    erl_sub_bits_init(
        sb,
        SUB_BITS_MUTABLE,
        orig,
        usize::try_from(pinned.base).unwrap(),
        pinned.offset,
        pinned.size,
    );
    sb
}

#[inline(always)]
fn writable_owner(term: Term) -> Option<(*const u64, BinaryView<'static>)> {
    let (bin_ref, binary) = binary_owner_view(term)?;
    binary
        .has_flags(BINARY_FLAG_WRITABLE)
        .then_some((bin_ref, binary))
}

// Port of BinRef and SUB_BITS resolution in erts/emulator/beam/erl_bits.c:1928-2009, OTP-29.1.1.
fn binary_owner_view(term: Term) -> Option<(*const u64, BinaryView<'static>)> {
    let original = match term.header()? & 63 {
        SUB_BITS => Term(boxed_word(term, 4)),
        BIN_REF => term,
        _ => return None,
    };
    if original.header()? & 63 != BIN_REF {
        return None;
    }
    // SAFETY: the running process keeps the boxed BinRef live.
    let bin_ref = unsafe { original.raw_ptr() };
    let header = boxed_word(original, 1) as *const u64;
    // SAFETY: the live BinRef retains the Binary whose flags word this is.
    if unsafe { header.read() } & BIN_FLAG_MAGIC != 0 {
        return None;
    }
    // SAFETY: the BinRef's reference keeps this Binary live for the resulting view.
    Some((bin_ref, unsafe { BinaryView::from_header(header) }))
}

/// Whether the term is the active writable binary handle.
pub fn is_writable_binary(term: Term) -> bool {
    sub_bits_flags(term) == SUB_BITS_MUTABLE | SUB_BITS_VOLATILE && writable_owner(term).is_some()
}

/// Current capacity of a writable owner's backing allocation, in bytes.
pub fn writable_capacity(term: Term) -> Option<usize> {
    writable_owner(term).and_then(|(_, binary)| binary.capacity())
}

/// Return the writable binary's heap `BinRef` address for young/old accounting.
pub(crate) fn writable_bin_ref_address(term: Term) -> Option<usize> {
    writable_owner(term).map(|(bin_ref, _)| bin_ref as usize)
}

// Port of erts/emulator/beam/erl_bits.c (erts_bs_append_checked: br->val->intern.flags),
// OTP-29.1.1.
pub(crate) fn binary_owner_is_writable(term: Term) -> bool {
    debug_assert_eq!(term.header(), Some(super::HEADER_BIN_REF));
    let flags = boxed_word(term, 1) as *const u64;
    // SAFETY: the live BinRef retains the Binary whose flags word this is.
    unsafe { flags.read() & BINARY_FLAG_WRITABLE != 0 }
}

// Port of erts/emulator/beam/erl_bits.h (ErlSubBits.end), OTP-29.1.1.
#[inline]
fn sub_bits_end(term: Term) -> usize {
    usize::from_ne_bytes(boxed_word(term, 3).to_ne_bytes())
}

/// Set a context's absolute bit offset, preserving it on an invalid offset.
// Port of erts/emulator/beam/emu/bs_instrs.tab (bs_set_position), OTP-29.1.1.
pub fn set_match_position(term: Term, position: usize) -> bool {
    if !is_match_context(term) || position > sub_bits_end(term) {
        return false;
    }
    super::write_tagged(term.bits(), 16 - 2, position as u64);
    true
}

/// End the unique writer's lifetime before sharing, matching, or sending a binary.
// Port of erts/emulator/beam/erl_bits.c (erts_pin_writable_binary), OTP-29.1.1.
#[inline]
pub fn writable_finalize(term: Term) {
    if sub_bits_flags(term) & SUB_BITS_VOLATILE != 0 {
        let original = Term(boxed_word(term, 4));
        debug_assert_eq!(original.header(), Some(super::HEADER_BIN_REF));
        // SAFETY: the running process owns the live volatile SubBits.
        let sub_bits = unsafe { term.raw_ptr() }.cast_mut();
        // SAFETY: the SubBits keeps its original BinRef live.
        let bin_ref = unsafe { original.raw_ptr() }.cast_mut();
        // SAFETY: the running process owns both and can clear their writer state.
        unsafe { super::erts_pin_writable_binary(sub_bits, bin_ref) };
    }
}

/// A retained `Binary*` (`br->val`) and the bytes of a byte-aligned bitstring it keeps alive.
/// A resource Binary retains the resource's memory through its destructor.
pub struct BinarySpan {
    owner: BinaryOwner,
    base: usize,
    len: usize,
}

impl BinarySpan {
    /// The referenced bytes, valid while this span holds its count.
    pub fn bytes(&self) -> &[u8] {
        // SAFETY: the retained Binary keeps this byte range live and is no longer writable.
        unsafe { slice::from_raw_parts(self.base as *const u8, self.len) }
    }

    /// The retained Binary.
    pub fn owner(&self) -> &BinaryOwner {
        &self.owner
    }
}

/// The byte-aligned, immutable off-heap range extracted by `ERTS_GET_BITSTRING_REF`.
// Port of erts/emulator/beam/erl_bits.h (ERTS_GET_BITSTRING_REF), OTP-29.1.1.
pub fn binary_span(term: Term) -> Option<BinarySpan> {
    let view = BinRef::try_from(term).ok()?;
    let owner = view.retain_owner()?;
    if owner.is_writable() {
        return None;
    }
    if !view.start_bit().is_multiple_of(8) || !view.bit_len().is_multiple_of(8) {
        return None;
    }
    Some(BinarySpan {
        owner,
        base: view.window().as_ptr() as usize + view.start_bit() / 8,
        len: view.bit_len() / 8,
    })
}

/// Return a mutable slice of the active writer's reserved data.
///
/// # Safety
/// `term` must be the unique active writer owned by `heap`. The caller must keep its
/// payload stable and free of aliased access for the heap borrow.
// Port of erts/emulator/beam/erl_bits.c (erts_bs_append_checked: EBS->erts_current_bin),
// OTP-29.1.1.
pub unsafe fn writable_bytes_mut(
    term: Term,
    _heap: &mut (impl HeapAlloc + ?Sized),
) -> Option<&mut [u8]> {
    if sub_bits_flags(term) != SUB_BITS_MUTABLE | SUB_BITS_VOLATILE {
        return None;
    }
    let (_, binary) = writable_owner(term)?;
    Some(
        binary
            .bytes_mut_unique(binary.apparent_size().unwrap_or(0))
            .expect("unique writable Binary reference"),
    )
}

/// A normal off-heap result that a BIF still holds privately while it fills the payload.
///
/// [`Self::with_bytes_mut`] resolves the term after a trap and checks the owner on every access.
/// The caller must keep the original and its sub-binaries private and use the view without
/// allocating on the process heap.
// Port of erts/emulator/beam/erl_bits.c (erts_new_bitstring) and erl_bif_binary.c
// (binary_copy_trap: "This function cannot be traced, so it's safe to update the contents"),
// OTP-29.1.1.
pub struct UninitBitstring {
    term: Term,
}

impl UninitBitstring {
    /// Rebuild the handle of an off-heap result from a trap argument.
    pub fn from_term(term: Term) -> Option<Self> {
        let handle = Self { term };
        handle.payload_len()?;
        Some(handle)
    }

    fn payload_len(&self) -> Option<usize> {
        let (_, binary) = binary_owner_view(self.term)?;
        if binary.has_flags(BINARY_FLAG_WRITABLE) {
            return None;
        }
        let view = BinRef::try_from(self.term).ok()?;
        let len = binary.len()?;
        (view.start_bit() == 0 && view.bit_len().div_ceil(8) == len).then_some(len)
    }

    /// Run `body` on the whole payload while the result stays private.
    /// `body` must not allocate on the heap.
    pub fn with_bytes_mut<R>(&mut self, body: impl FnOnce(&mut [u8]) -> R) -> Option<R> {
        let len = self.payload_len()?;
        let (_, binary) = binary_owner_view(self.term)?;
        Some(body(binary.bytes_mut_unique(len)?))
    }
}

// Port of erts/emulator/beam/erl_binary.h (erts_bin_realloc) and erl_bits.c
// (GROW_PROC_BIN_SIZE), OTP-29.1.1.
fn resize_writable_binary(binary: BinaryView<'_>, new_len: usize) -> (*const u64, bool) {
    let capacity = binary
        .capacity()
        .expect("live writable Binary has orig_size");
    binary.set_flags(BINARY_FLAG_ACTIVE_WRITER);
    if new_len > capacity {
        let mut allocation = BinaryBlock::borrow_from_view(binary);
        allocation.realloc(grow_proc_binary_size(new_len));
        allocation.set_apparent_size(new_len);
        (allocation.header_ptr(), true)
    } else {
        binary.set_apparent_size(new_len);
        (binary.header_ptr(), false)
    }
}

// Port of erts/emulator/beam/erl_bits.c (erts_bs_private_append_checked, writable case),
// OTP-29.1.1.
#[cold]
#[inline(never)]
pub(crate) fn prepare_private_append(
    term: Term,
    new_bits: usize,
    allow_shrink: bool,
) -> Result<bool, TermError> {
    let Some((bin_ref, binary)) = writable_owner(term) else {
        return Ok(false);
    };
    if sub_bits_flags(term) != SUB_BITS_MUTABLE | SUB_BITS_VOLATILE {
        return Ok(false);
    }
    let adjustment = binary.bytes_ptr() as usize & 3;
    let current = sub_bits_end(term) - adjustment * 8;
    if (new_bits < current && !allow_shrink) || new_bits > isize::MAX as usize {
        return Err(TermError::SystemLimit);
    }
    let (header, grew) = resize_writable_binary(binary, new_bits.div_ceil(8));
    if grew {
        store_at(bin_ref.cast_mut().wrapping_add(1), header as u64);
    }
    super::write_tagged(term.bits(), 24 - 2, (new_bits + adjustment * 8) as u64);
    Ok(true)
}

// Port of erts/emulator/beam/erl_bits.c (build_writable_bitstring), OTP-29.1.1.
fn build_writable_bitstring<H: HeapAlloc + ?Sized>(
    heap: &mut H,
    hp: *mut u64,
    binary: BinaryBlock,
    bit_len: usize,
    apparent_size_bits: usize,
) -> (Term, usize) {
    let data = binary.view().bytes_ptr() as usize;
    let owner = binary.into_reference();
    let bin_ref = hp.wrapping_add(5);
    store_at(bin_ref, super::HEADER_BIN_REF);
    store_at(bin_ref.wrapping_add(1), owner.header_ptr() as u64);
    heap.link_bin_ref(
        bin_ref,
        true,
        (apparent_size_bits.div_ceil(8) / 8) as u64,
        Some(owner),
    );
    let term = erl_sub_bits_init(
        hp,
        SUB_BITS_MUTABLE | SUB_BITS_VOLATILE,
        Term::from_ptr(bin_ref, 2),
        data,
        0,
        bit_len,
    );
    (term, data)
}

impl<H: HeapAlloc + ?Sized> TermBuilder<'_, H> {
    // Port of the heap reservation before build_writable_bitstring in
    // erts/emulator/beam/erl_bits.c (erts_bs_private_append_checked, erts_bs_init_writable),
    // OTP-29.1.1.
    pub(crate) fn install_writable_binary(
        &mut self,
        binary: BinaryBlock,
        bit_len: usize,
        apparent_size_bits: usize,
        fragment_only: bool,
    ) -> (Term, usize) {
        let hp = if fragment_only {
            self.heap
                .alloc_fragment_only(8)
                .unwrap_or_else(|| crate::erl_vm_h::allocation_oom(8, 512))
        } else {
            self.heap.alloc_halloc(8)
        };
        build_writable_bitstring(self.heap, hp, binary, bit_len, apparent_size_bits)
    }

    // Port of erts/emulator/beam/erl_bits.c (erts_bs_append_checked, writable case), OTP-29.1.1.
    #[inline]
    pub(crate) fn writable_successor_inner(
        &mut self,
        source: Term,
        requested_bits: Option<usize>,
        extra_bits: usize,
        unit: usize,
    ) -> Result<Option<(Term, usize, usize, bool)>, TermError> {
        if sub_bits_flags(source) != SUB_BITS_MUTABLE | SUB_BITS_VOLATILE {
            return Ok(None);
        }
        let Some((bin_ref, binary)) = writable_owner(source) else {
            return Ok(None);
        };
        let data = binary.bytes_ptr() as usize;
        let end = sub_bits_end(source) - (data & 3) * 8;
        if unit > 1 && ((unit == 8 && end & 7 != 0) || (unit != 8 && !end.is_multiple_of(unit))) {
            return Err(TermError::BadArg);
        }
        let new_bits = match requested_bits {
            Some(bits) => bits,
            None => end.checked_add(extra_bits).ok_or(TermError::SystemLimit)?,
        };
        if new_bits < end || new_bits > isize::MAX as usize {
            return Err(TermError::SystemLimit);
        }
        if new_bits == end {
            return Ok(Some((source, data, end, false)));
        }
        let flags = boxed_word(source, 1);
        super::write_tagged(source.bits(), 8 - 2, flags & !SUB_BITS_MUTABLE);
        self.heap
            .update_writable_binary_overhead_at(source, bin_ref as usize, end, new_bits);
        let (header, grew) = resize_writable_binary(binary, new_bits.div_ceil(8));
        if grew {
            store_at(bin_ref.cast_mut().wrapping_add(1), header as u64);
        }
        let original = Term(boxed_word(source, 4));
        let data = header.wrapping_add(4) as usize;
        let hp = self.heap.alloc_halloc(5);
        let term = erl_sub_bits_init(
            hp,
            SUB_BITS_MUTABLE | SUB_BITS_VOLATILE,
            original,
            data,
            0,
            new_bits,
        );
        Ok(Some((term, data, end, grew)))
    }

    /// Build the fresh writable binary for a source that failed the active-writer check.
    // Port of erts/emulator/beam/erl_bits.c (erts_bs_append_checked, not_writable),
    // OTP-29.1.1.
    pub fn append_nonwritable(
        reservation: HAllocReservation<'_>,
        source: Term,
        extra_bits: usize,
        unit: usize,
    ) -> Result<(Term, usize, usize), TermError> {
        let source = BinRef::try_from(source).map_err(|_| TermError::BadArg)?;
        let prefix_bits = source.bit_len();
        if unit > 1 && !prefix_bits.is_multiple_of(unit) {
            return Err(TermError::BadArg);
        }
        let total_bits = prefix_bits
            .checked_add(extra_bits)
            .ok_or(TermError::SystemLimit)?;
        let total_bytes = total_bits.div_ceil(8);
        let capacity = grow_proc_binary_size(total_bytes).max(256);
        let allocation = BinaryBlock::new(
            capacity,
            BINARY_FLAG_WRITABLE | BINARY_FLAG_ACTIVE_WRITER,
            total_bytes,
        );
        let hp = reservation
            .heap
            .heap_only_alloc(reservation.used_words)
            .into_ptr(8);
        let heap = reservation.heap;
        let (term, data) = build_writable_bitstring(heap, hp, allocation, total_bits, total_bits);
        // SAFETY: the source stays live across the heap reservation, which only bumps HTop.
        // The fresh Binary owns a disjoint region of at least NBYTES(prefix_bits).
        unsafe {
            copy_binary_to_buffer_raw(
                data as *mut u8,
                0,
                source.window().as_ptr(),
                source.start_bit(),
                prefix_bits,
            );
        }
        Ok((term, data, prefix_bits))
    }
}

// Port of erts/emulator/beam/erl_bits.h:560-577 (erts_cmp_bits), OTP-29.1.1. ERTS_GLB_INLINE:
// the aligned memcmp case is inlined into `eq` and `erts_cmp_compound`; only the unaligned walk
// is the out-of-line `erts_cmp_bits__`.
#[inline(always)]
pub(crate) fn erts_cmp_bits(a: super::BinRef<'_>, b: super::BinRef<'_>, size: usize) -> isize {
    debug_assert!(size <= a.bit_len() && size <= b.bit_len());
    if size == 0 {
        return 0;
    }
    if (a.start_bit() | b.start_bit() | size).is_multiple_of(8) {
        let a = (a.base as *const u8).wrapping_add(a.start_bit() / 8);
        let b = (b.base as *const u8).wrapping_add(b.start_bit() / 8);
        // SAFETY: the live left bitstring contains size bits from this byte-aligned base.
        let a = unsafe { slice::from_raw_parts(a, size / 8) };
        // SAFETY: the live right bitstring contains size bits from this byte-aligned base.
        let b = unsafe { slice::from_raw_parts(b, size / 8) };
        return a.cmp(b) as isize;
    }
    let (a, a_offset) = a.byte_window();
    let (b, b_offset) = b.byte_window();
    erts_cmp_bits_unaligned(a, a_offset, b, b_offset, size)
}

// Port of erts/emulator/beam/erl_bits.c (erts_cmp_bits__), OTP-29.1.1.
#[inline(never)]
fn erts_cmp_bits_unaligned(
    a: &[u8],
    mut a_offset: usize,
    b: &[u8],
    mut b_offset: usize,
    mut size: usize,
) -> isize {
    let get_bit = |bytes: &[u8], offset: usize| (bytes[offset / 8] >> (7 - offset % 8)) & 1;
    // Align the left input, then compare whole bytes before walking the tail.
    while !a_offset.is_multiple_of(8) && size != 0 {
        let diff = isize::from(get_bit(a, a_offset)) - isize::from(get_bit(b, b_offset));
        if diff != 0 {
            return diff;
        }
        a_offset += 1;
        b_offset += 1;
        size -= 1;
    }
    let lshift = b_offset % 8;
    while size >= 8 {
        let mut b_byte = b[b_offset / 8] << lshift;
        if lshift != 0 {
            b_byte |= b[b_offset / 8 + 1] >> (8 - lshift);
        }
        let diff = isize::from(a[a_offset / 8]) - isize::from(b_byte);
        if diff != 0 {
            return diff;
        }
        a_offset += 8;
        b_offset += 8;
        size -= 8;
    }
    for i in 0..size {
        let diff = isize::from(get_bit(a, a_offset + i)) - isize::from(get_bit(b, b_offset + i));
        if diff != 0 {
            return diff;
        }
    }
    0
}

pub(crate) struct AlignedBinaryBytes {
    data: NonNull<u8>,
    len: usize,
}

impl AlignedBinaryBytes {
    // Port of erts/emulator/beam/erl_term_hashing.c (make_internal_hash), OTP-29.1.1.
    #[cold]
    pub(crate) fn copy_from(source: &[u8], offset: usize, bits: usize) -> Self {
        let len = bits.div_ceil(8);
        let end = offset.checked_add(bits).expect("bit range overflow");
        assert!(end.div_ceil(8) <= source.len());
        let data = erts_alloc_fnf(ErtsAlcType::TMP, len)
            .unwrap_or_else(|_| erts_alloc_enomem(ErtsAlcType::TMP, len));
        // SAFETY: the source covers the requested bits and the new block holds all destination bytes.
        unsafe { copy_binary_to_buffer_raw(data.as_ptr(), 0, source.as_ptr(), offset, bits) };
        Self { data, len }
    }

    pub(crate) fn as_slice(&self) -> &[u8] {
        // SAFETY: the copy initialized all destination bytes and the block outlives the borrow.
        unsafe { slice::from_raw_parts(self.data.as_ptr(), self.len) }
    }
}

impl Drop for AlignedBinaryBytes {
    // Port of erts/emulator/beam/erl_bits.h:644 (erts_free_aligned_binary_bytes), OTP-29.1.1.
    fn drop(&mut self) {
        erts_free(ErtsAlcType::TMP, self.data);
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
        slice::from_raw_parts(base.wrapping_add(offset / 8), size / 8)
    }))
}

pub(crate) fn with_unaligned_binary_bytes<R>(
    source: &[u8],
    offset: usize,
    bits: usize,
    body: impl FnOnce(&[u8]) -> R,
) -> R {
    body(AlignedBinaryBytes::copy_from(source, offset, bits).as_slice())
}

/// Forward bit copy into initialized storage, preserving destination bits outside the range.
/// The caller has bounded both bit ranges to their slices.
#[inline]
pub(crate) fn copy_bits_fwd(
    destination: &mut [u8],
    destination_start: usize,
    source: &[u8],
    source_start: usize,
    bit_count: usize,
) {
    // SAFETY: MaybeUninit<u8> has the same layout as u8. Every byte is initialized
    // for the masked reads, and the copier only ever writes initialized u8 values.
    let destination = unsafe {
        slice::from_raw_parts_mut(
            destination.as_mut_ptr().cast::<MaybeUninit<u8>>(),
            destination.len(),
        )
    };
    // SAFETY: every destination byte is initialized before the copier can mask it.
    unsafe {
        erts_copy_bits_fwd(
            destination,
            destination_start,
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
    if bit_count != 0 {
        assert!(
            source_start
                .checked_add(bit_count)
                .is_some_and(|end| end.div_ceil(8) <= source.len())
        );
    }
    // SAFETY: the source bounds were checked above, and the caller owns the destination.
    unsafe {
        copy_binary_to_buffer_raw(
            destination,
            destination_start,
            source.as_ptr(),
            source_start,
            bit_count,
        )
    };
}

/// Copy a validated bit range from one bitstring base to another.
///
/// # Safety
/// Both ranges must be live and disjoint through their last bit. The destination must be
/// exclusively writable, and any partial prefix byte at the destination must be initialized.
// Port of erts/emulator/beam/erl_bits.h:541-557 (copy_binary_to_buffer), OTP-29.1.1.
#[inline]
pub unsafe fn copy_binary_to_buffer_raw(
    destination: *mut u8,
    destination_start: usize,
    source: *const u8,
    source_start: usize,
    bit_count: usize,
) {
    // SAFETY: this entry and the shared copy have the same range and initialization contract.
    unsafe {
        copy_binary_to_buffer_inner::<false>(
            destination,
            destination_start,
            source,
            source_start,
            bit_count,
        )
    };
}

/// The byte copy in the `HEAP_BITSTRING` expansion has a compile-time bound of 64 bytes.
///
/// # Safety
/// The ranges must satisfy the contract of [`copy_binary_to_buffer_raw`]. For `HEAP_BITS`,
/// the destination is the payload of a reserved heap bitstring.
// Port of erts/emulator/beam/erl_bits.h:170-176 and :541-557 (HEAP_BITSTRING and
// copy_binary_to_buffer), OTP-29.1.1.
#[inline(always)]
pub(super) unsafe fn copy_binary_to_buffer_inner<const HEAP_BITS: bool>(
    destination: *mut u8,
    destination_start: usize,
    source: *const u8,
    source_start: usize,
    bit_count: usize,
) {
    if bit_count == 0 {
        return;
    }
    let destination = destination.wrapping_add(destination_start / 8);
    let source = source.wrapping_add(source_start / 8);
    if (destination_start | source_start | bit_count) & 7 == 0 {
        let bytes = bit_count / 8;
        #[cfg(target_arch = "x86_64")]
        if HEAP_BITS {
            // The x86 OTP build expands the bounded sys_memcpy into head and tail stores
            // with a scalar loop over the whole words between them.
            // SAFETY: both disjoint ranges hold the nonzero byte count. Each size branch
            // reads and writes only the applicable head, tail and interior of the range.
            unsafe {
                std::arch::asm!(
                    "cmp {bytes}, 8",
                    "jb 4f",
                    "mov {word}, [{source}]",
                    "mov [{destination}], {word}",
                    "mov {word}, [{source} + {bytes} - 8]",
                    "mov [{destination} + {bytes} - 8], {word}",
                    "and {bytes}, -8",
                    "cmp {bytes}, 8",
                    "je 7f",
                    "mov {offset:e}, 8",
                    "2:",
                    "mov {word}, [{source} + {offset}]",
                    "mov [{destination} + {offset}], {word}",
                    "add {offset}, 8",
                    "cmp {offset}, {bytes}",
                    "jb 2b",
                    "jmp 7f",
                    "4:",
                    "test {bytes:l}, 4",
                    "jz 5f",
                    "mov {word:e}, [{source}]",
                    "mov [{destination}], {word:e}",
                    "mov {word:e}, [{source} + {bytes} - 4]",
                    "mov [{destination} + {bytes} - 4], {word:e}",
                    "jmp 7f",
                    "5:",
                    "mov {word:l}, [{source}]",
                    "mov [{destination}], {word:l}",
                    "test {bytes:l}, 2",
                    "jz 7f",
                    "mov {word:x}, [{source} + {bytes} - 2]",
                    "mov [{destination} + {bytes} - 2], {word:x}",
                    "7:",
                    source = in(reg) source,
                    destination = in(reg) destination,
                    bytes = inout(reg) bytes => _,
                    word = out(reg) _,
                    offset = out(reg) _,
                    options(nostack),
                );
            }
            return;
        }
        // SAFETY: the caller keeps both disjoint ranges live for all bytes.
        unsafe { std::ptr::copy_nonoverlapping(source, destination, bytes) };
    } else {
        let start = destination_start % 8;
        let end = start + bit_count;
        let source_offset = source_start % 8;
        // SAFETY: the caller keeps the source live through the last bit read by the copy.
        let source =
            unsafe { slice::from_raw_parts(source, (source_offset + bit_count).div_ceil(8)) };
        // SAFETY: the caller provided exclusive access to every byte touched by this copy.
        let destination = unsafe {
            slice::from_raw_parts_mut(destination.cast::<MaybeUninit<u8>>(), end.div_ceil(8))
        };
        if !end.is_multiple_of(8) && (start == 0 || end >= 8) {
            // The final mask reads the old byte. Only a partial prefix byte has prior data.
            destination[end / 8].write(0);
        }
        // SAFETY: the prefix and any new partial end byte are initialized, as this copy needs.
        unsafe { erts_copy_bits_fwd(destination, start, source, source_offset, bit_count) };
    }
}

// Port of erts/emulator/beam/erl_bits.c:2389 (erts_copy_bits_fwd), OTP-29.1.1.
// The caller must initialize any destination byte whose bits are only partially overwritten.
unsafe fn erts_copy_bits_fwd(
    destination: &mut [MaybeUninit<u8>],
    destination_start: usize,
    source: &[u8],
    source_start: usize,
    bit_count: usize,
) {
    if bit_count == 0 {
        return;
    }
    let source = &source[source_start / 8..];
    let destination = &mut destination[destination_start / 8..];
    let mut source_index = 0;
    let mut destination_index = 0;
    let source_offset = source_start % 8;
    let destination_offset = destination_start % 8;
    let destination_end_offset = (destination_offset + bit_count) % 8;
    let left_mask = if destination_offset == 0 {
        0
    } else {
        0xff >> destination_offset
    };
    let right_mask = if destination_end_offset == 0 {
        0
    } else {
        ((1_u8 << destination_end_offset) - 1) << (8 - destination_end_offset)
    };

    // Masked writes are confined to the partial bytes initialized by the caller.
    let mask_bits = |destination: &mut MaybeUninit<u8>, bits: usize, mask: u8| {
        // SAFETY: the caller initialized the partially overwritten destination byte.
        let old = unsafe { destination.assume_init() };
        let bits = u8::try_from(bits & usize::from(mask)).expect("byte mask");
        destination.write(bits | (old & !mask));
    };

    if destination_offset + bit_count < 8 {
        let mask = if left_mask & right_mask != 0 {
            left_mask & right_mask
        } else {
            left_mask | right_mask
        };
        let bits = if source_offset == destination_offset {
            usize::from(source[source_index])
        } else if source_offset > destination_offset {
            let shift = source_offset - destination_offset;
            let mut bits = usize::from(source[source_index]) << shift;
            if source_offset + bit_count > 8 {
                bits |= usize::from(source[source_index + 1]) >> (8 - shift);
            }
            bits
        } else {
            usize::from(source[source_index]) >> (destination_offset - source_offset)
        };
        mask_bits(&mut destination[destination_index], bits, mask);
        return;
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
                usize::from(source[source_index]),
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
                usize::from(source[source_end]),
                right_mask,
            );
        }
        return;
    }

    let (mut bits, left_shift, right_shift) = if source_offset > destination_offset {
        let left_shift = source_offset - destination_offset;
        let right_shift = 8 - left_shift;
        let bits = usize::from(source[source_index]);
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
        bits = usize::from(source[source_index]);
        source_index += 1;
        let first = first | (bits >> right_shift);
        mask_bits(&mut destination[destination_index], first, left_mask);
        destination_index += 1;
    }

    while count != 0 {
        let high = bits << left_shift;
        bits = usize::from(source[source_index]);
        source_index += 1;
        #[expect(
            clippy::cast_possible_truncation,
            reason = "erts erl_bits.c erts_copy_bits_fwd assigns the low byte to *dst"
        )]
        let byte = (high | (bits >> right_shift)) as u8;
        destination[destination_index].write(byte);
        destination_index += 1;
        count -= 1;
    }

    if right_mask != 0 {
        let mut last = bits << left_shift;
        if (usize::from(right_mask) << right_shift) & 0xff != 0 {
            bits = usize::from(source[source_index]);
            last |= bits >> right_shift;
        }
        mask_bits(&mut destination[destination_index], last, right_mask);
    }
}
