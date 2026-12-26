//! Binaries built from iolists: output binaries for `iolist_to_binary`, iovec sub-bitstrings, shrinking and pinning of writable binaries.
//!
//! Port of erts/emulator/beam/erl_bits.c (`erts_shrink_binary_term`, `erts_pin_writable_binary`) and
//! erl_iolist.c, OTP-29.1.1.

use super::bitstring::binary_payload;
use super::bitstring::erl_sub_bits_init;
use super::{load_at, read_tagged, store_at, write_tagged};
use crate::{HEAP_BITS, HeapAlloc, Term};
use std::ptr::NonNull;

/// One used element of a `term_to_iovec` I/O vector (`iov[ix]` with `termv[ix]`).
pub enum IovecSegment {
    /// `termv[ix]`: the input bitstring whose Binary the element references, `len` bytes.
    Term {
        /// The referenced bitstring term.
        term: Term,
        /// `iov_len`.
        len: usize,
    },
    /// `len` bytes at `offset` of the result binary.
    Own {
        /// The byte offset in `result_bin` (after `realloc_offset`).
        offset: usize,
        /// `iov_len`.
        len: usize,
    },
}

/// Publish the initialized interval of a common iovec copy buffer as a sub-bitstring.
///
/// # Safety
/// The BinRef must own the live copy buffer at `base`, and the interval must be initialized.
// Port of erts/emulator/beam/erl_iolist.c (generic_iolist_copy_vec_enqueue), OTP-29.1.1.
pub(super) unsafe fn iolist_iovec_sub_bits(
    heap: &mut impl HeapAlloc,
    bin_ref: Term,
    base: usize,
    offset: usize,
    size: usize,
) -> Term {
    erl_sub_bits_init(heap.alloc_halloc(5), 0, bin_ref, base, offset, size)
}

/// Publish the initialized prefix of a binary built by a BIF.
///
/// # Safety
/// The caller must exclusively own the freshly built binary and have initialized the first
/// `size` bytes, which must fit the original allocation. No payload view may survive this call.
// Port of erts/emulator/beam/erl_bits.c:2881-2904 (erts_shrink_binary_term), OTP-29.1.1.
#[inline]
pub unsafe fn erts_shrink_binary_term(term: Term, size: usize) -> Term {
    let header = read_tagged(term.0, -2);
    if header & 63 == HEAP_BITS {
        debug_assert!(read_tagged(term.0, 8 - 2) >= (size * 8) as u64);
        write_tagged(term.0, 8 - 2, (size * 8) as u64);
    } else {
        // SAFETY: the other result from erts_new_binary is a normal refc binary.
        unsafe { shrink_refc_binary_term(term, size) };
    }
    term
}

#[cold]
unsafe fn shrink_refc_binary_term(term: Term, size: usize) {
    // SAFETY: the caller holds the fresh normal refc term, whose BinRef owns the Binary.
    let (_, original_size) = unsafe { binary_payload(term) };
    debug_assert!(size <= original_size);
    let bin_ref = Term(read_tagged(term.0, 32 - 2));
    let header = read_tagged(bin_ref.0, 8 - 2) as *mut u64;
    write_tagged(term.0, 24 - 2, (size * 8) as u64);

    // OTP 29.1.1 tests the end offset after assigning it, so it calls erts_bin_realloc.
    // SAFETY: this is the unique owner and the Binary header records its allocation size.
    let view = unsafe { arinsal_alloc::raw::BinaryView::from_header(header) };
    let mut allocation = arinsal_alloc::typed::BinaryBlock::borrow_from_view(view);
    allocation.realloc(size);
    allocation.set_apparent_size(size);
    let header = allocation.header_ptr();
    write_tagged(bin_ref.0, 8 - 2, header as u64);
    write_tagged(term.0, 8 - 2, header.wrapping_add(4) as u64);
}

/// Pin a writable binary after the caller resolved the `ErlSubBits` and its `BinRef`.
///
/// Nearly always there is nothing to pin. The test is part of the callers, so that their code does
/// not depend on what a profile says about this call.
///
/// # Safety
///
/// Both pointers must address the live objects, and a volatile sub-bitstring must belong to
/// the current process and reference its writable binary allocation.
// Port of erts/emulator/beam/erl_bits.c:2051 (erts_pin_writable_binary), OTP-29.1.1.
#[inline(always)]
pub unsafe fn erts_pin_writable_binary(sub: *mut u64, bin_ref: *mut u64) {
    let base_flags = sub.wrapping_add(1);
    if load_at(base_flags) & crate::bits::SUB_BITS_VOLATILE == 0 {
        return;
    }
    let value = bin_ref.wrapping_add(1);
    let binary = load_at(value) as *mut u64;
    let flags = load_at(binary);
    let mut pinned_header = binary.cast_const();
    let writable_flags = crate::bits::BINARY_FLAG_WRITABLE | crate::bits::BINARY_FLAG_ACTIVE_WRITER;
    if flags & writable_flags != 0 {
        let apparent_size = usize::try_from(load_at(binary.wrapping_add(1))).unwrap();
        let capacity = usize::try_from(load_at(binary.wrapping_add(3))).unwrap();
        debug_assert!(capacity >= apparent_size);
        debug_assert_eq!(flags & !writable_flags, 0);
        store_at(binary, 0);
        if capacity.wrapping_sub(apparent_size) >= 8 {
            // SAFETY: the live BinRef points to a non-null Binary.
            let binary = unsafe { NonNull::new_unchecked(binary) };
            // SAFETY: pinning owns the only reference. The BinRef and base are updated below.
            pinned_header =
                unsafe { arinsal_alloc::raw::erts_bin_realloc(binary, apparent_size) }.as_ptr();
            store_at(value, pinned_header as u64);
        }
    }
    store_at(base_flags, pinned_header.wrapping_add(4) as u64);
}

/// A newly allocated bitstring whose payload stays borrowed at the returned allocation address.
///
/// The heap borrow prevents collection or resize until the caller finishes filling the payload.
// Port of erts/emulator/beam/erl_bits.c (`erts_new_bitstring`), OTP-29.1.1.
pub struct UninitBitstringWithAddress<'heap> {
    term: Term,
    payload: &'heap mut [u8],
}

impl<'heap> UninitBitstringWithAddress<'heap> {
    /// Allocates the term and retains the payload pointer returned by `erts_new_bitstring`.
    pub fn allocate_bits<H: HeapAlloc + ?Sized>(heap: &'heap mut H, bit_len: usize) -> Self {
        let (term, address) = crate::TermBuilder::new(heap).bitstring_with_address(bit_len);
        let byte_len = bit_len.div_ceil(8);
        let pointer = NonNull::new(address as *mut u8).unwrap_or_else(NonNull::dangling);
        // SAFETY: `bitstring_with_address` returns a payload covering `byte_len`; the mutable
        // heap borrow prevents a collection or resize until this view is dropped. The term
        // retains the off-heap owner for the same interval.
        let payload = unsafe { std::slice::from_raw_parts_mut(pointer.as_ptr(), byte_len) };
        if !bit_len.is_multiple_of(8)
            && let Some(last) = payload.last_mut()
        {
            *last = 0;
        }
        Self { term, payload }
    }

    /// The allocated bitstring term.
    #[inline(always)]
    pub fn term(&self) -> Term {
        self.term
    }

    /// Fills the allocation through the address returned at allocation time.
    #[inline(always)]
    pub fn with_bytes_mut<R>(&mut self, body: impl FnOnce(&mut [u8]) -> R) -> R {
        body(self.payload)
    }
}
