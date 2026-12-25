//! `Uninit`: reserved heap words that an in-place term constructor consumes, with the bitstring and bignum writers on it.
//!
//! Port of the `HAlloc`/`HeapOnlyAlloc` reservation in erts/emulator/beam/erl_vm.h and the in-place builders of
//! erl_term.h, erl_bits.c (`erts_wrap_refc_bitstring`) and erl_bif_binary.c (`do_decode_unsigned`), OTP-29.1.1.

use super::bin_ref::BinRef;
use super::bitstring::{
    erl_sub_bits_init, erts_build_sub_bitstring, init_heap_bits, wrap_refc_bitstring,
    write_heap_bitstring,
};
use super::boxed::make_pos_bignum_header;
use super::heap_alloc::write_record_instance;
use super::{cons_at, make_list, store_at};
use crate::{HeapAlloc, Term, TermError};
use std::marker::PhantomData;
use std::mem::MaybeUninit;
use std::ptr::NonNull;

/// A heap pointer tied to the exclusive borrow of the allocation's owner.
// Port of the `Eterm *` returned by HAlloc/HeapOnlyAlloc, erl_vm.h, OTP-29.1.1.
#[repr(transparent)]
struct Hp<'h>(NonNull<u64>, PhantomData<&'h mut [MaybeUninit<u64>]>);

/// Reserved heap words that can be consumed by an in-place term constructor.
/// The heap remains borrowed until initialization consumes the reservation.
// Port of HAlloc/HeapOnlyAlloc in erts/emulator/beam/erl_vm.h, OTP-29.1.1.
#[must_use]
pub struct Uninit<'h> {
    hp: Hp<'h>,
    words: usize,
}

impl<'h> From<&'h mut [u64]> for Uninit<'h> {
    /// Borrow an initialized scratch array for term construction.
    // Port of erts/emulator/beam/erl_term.h (CONS and TUPLEn), OTP-29.1.1.
    #[inline]
    fn from(words: &'h mut [u64]) -> Self {
        let (hp, len) = (words.as_mut_ptr(), words.len());
        Self::from_allocation(words, hp, len)
    }
}

impl<'h> From<&'h mut [MaybeUninit<u64>]> for Uninit<'h> {
    /// Borrow an uninitialized scratch array for term construction.
    // Port of erts/emulator/beam/erl_term.h (CONS and TUPLEn), OTP-29.1.1.
    #[inline]
    fn from(words: &'h mut [MaybeUninit<u64>]) -> Self {
        let (hp, len) = (words.as_mut_ptr().cast(), words.len());
        Self::from_allocation(words, hp, len)
    }
}

impl<'h> From<&'h mut arinsal_alloc::typed::AllocBlock> for Uninit<'h> {
    /// Borrow allocator-owned temporary heap words.
    // Port of erts/emulator/beam/erl_trace.c (trace_port_receive), OTP-29.1.1.
    #[inline]
    fn from(block: &'h mut arinsal_alloc::typed::AllocBlock) -> Self {
        let (hp, len) = (block.as_mut_ptr(), block.len());
        Self::from_allocation(block, hp, len)
    }
}

/// A term writer asked for more words than its `HAlloc` reservation holds.
///
/// Out of line and argument-free: the bound check in [`Uninit::take`] and [`Uninit::into_ptr`]
/// stays a compare and branch, with no formatting or panic location in the caller.
#[cold]
#[inline(never)]
fn heap_reservation_overrun() -> ! {
    panic!("term size differs from its heap reservation")
}

impl<'h> Uninit<'h> {
    /// Consume the reservation as uninitialized words and its starting heap pointer.
    // Port of HAlloc in erts/emulator/beam/erl_vm.h, OTP-29.1.1.
    #[inline(always)]
    pub fn into_words(self) -> (&'h mut [MaybeUninit<u64>], *mut u64) {
        let hp = self.hp.0.as_ptr();
        // SAFETY: this reservation exclusively borrows its owner and covers these words.
        let words = unsafe { std::slice::from_raw_parts_mut(hp.cast(), self.words) };
        (words, hp)
    }

    /// Tie an existing allocation to its owner. `hp` must name `words` newly reserved words
    /// belonging to that owner, including a non-null cursor for an empty reservation.
    #[inline(always)]
    pub(crate) fn from_allocation(_owner: &'h mut impl ?Sized, hp: *mut u64, words: usize) -> Self {
        // SAFETY: the allocator supplies a non-null cursor even for a zero-word reservation.
        let hp = unsafe { NonNull::new_unchecked(hp) };
        Self {
            hp: Hp(hp, PhantomData),
            words,
        }
    }

    /// Consume the reservation for the writer of all `words` words.
    ///
    /// erts sizes `HAlloc` for the `TUPLEn`/`CONS` written at `hp` and checks it only in
    /// DEBUG builds. This safe API keeps the bound in release as one compare and a branch to
    /// a cold out-of-line panic, so the caller's register allocation stays as without it.
    #[inline(always)]
    pub(crate) fn into_ptr(self, words: usize) -> *mut u64 {
        if words != self.words {
            heap_reservation_overrun();
        }
        self.hp.0.as_ptr()
    }

    /// Partition an allocation at the word offset used to advance the erts heap cursor.
    // Port of `hp += size` after TUPLE/CONS, erts/emulator/beam/erl_term.h, OTP-29.1.1.
    #[inline(always)]
    pub fn split_at(mut self, words: usize) -> (Self, Self) {
        let prefix = self.take(words);
        (prefix, self)
    }

    /// Take the prefix and advance the remaining reservation.
    ///
    /// erts sizes its `HAlloc` for the `hp += size` steps that follow and checks them only in
    /// DEBUG builds. This safe API keeps the bound in release as one compare and a branch to
    /// a cold out-of-line panic, so the caller's register allocation stays as without it.
    // Port of `hp += size` after TUPLE/CONS, erts/emulator/beam/erl_term.h, OTP-29.1.1.
    #[inline(always)]
    pub fn take(&mut self, words: usize) -> Self {
        if words > self.words {
            heap_reservation_overrun();
        }
        // SAFETY: the bound above keeps the split within the allocation or at its
        // one-past-end cursor.
        let next = unsafe { self.hp.0.add(words) };
        let hp = std::mem::replace(&mut self.hp, Hp(next, PhantomData));
        self.words -= words;
        Self { hp, words }
    }

    /// Write `CONS(hp, car, cdr)` into this reservation.
    // Port of erts/emulator/beam/erl_term.h (CONS), OTP-29.1.1.
    #[inline(always)]
    pub fn cons_at(self, car: Term, cdr: Term) -> Term {
        cons_at(self.into_ptr(2), car, cdr)
    }

    /// Tag the last cell of the reserved list prefix before the caller fills it.
    // Port of erts/emulator/beam/dist.c (erts_internal_dist_spawn_request_4), OTP-29.1.1.
    #[inline]
    pub fn last_cons(&self) -> Term {
        assert!(self.words >= 2);
        make_list(self.hp.0.as_ptr().wrapping_add(self.words - 2))
    }

    /// Write one option cell at the high end of the remaining prefix.
    /// The caller sets the last CDR to the reusable tail before exposing the list.
    // Port of erts/emulator/beam/dist.c (erts_internal_dist_spawn_request_4), OTP-29.1.1.
    #[inline]
    pub fn cons_from_end(&mut self, car: Term) -> Term {
        assert!(self.words >= 2);
        self.words -= 2;
        let hp = self.hp.0.as_ptr().wrapping_add(self.words);
        cons_at(hp, car, make_list(hp.wrapping_sub(2)))
    }

    /// Whether every word in this reservation was taken.
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.words == 0
    }

    /// The reserved cursor saved across slices of a trapping binary-to-list conversion.
    // Port of erts/emulator/beam/binary.c (ErtsB2LState.hp), OTP-29.1.1.
    #[inline]
    pub fn into_bin_list_cursor(self, bytes: usize) -> usize {
        self.into_ptr(2 * bytes).expose_provenance()
    }

    // Port of erts/emulator/beam/erl_record.c (erl_create_local_native_record), OTP-29.1.1.
    pub(crate) fn record_instance(self, definition: Term, values: &[Term]) -> Term {
        let hp = self.into_ptr(2 + values.len());
        write_record_instance(hp, definition, values.len(), |index| values[index])
    }

    // Port of erts/emulator/beam/erl_term.h (MAKE_FUN_HEADER) and external.c
    // (dec_term, NEW_FUN_EXT), OTP-29.1.1.
    pub(crate) fn local_fun(self, entry: &crate::FunEntry, free: &[Term]) -> Term {
        let hp = self.into_ptr(2 + free.len());
        store_at(
            hp,
            crate::fun::local_fun_header(entry.arity, u8::try_from(free.len()).unwrap()),
        );
        store_at(hp.wrapping_add(1), std::ptr::from_ref(entry) as u64);
        for (index, value) in free.iter().enumerate() {
            store_at(hp.wrapping_add(2 + index), value.bits());
        }
        Term::from_ptr(hp, 2)
    }

    // Port of erts_make_list_from_utf8_buf in erts/emulator/beam/erl_unicode.c, OTP-29.1.1.
    pub(crate) fn prepend_reverse_iter(
        self,
        mut values: impl DoubleEndedIterator<Item = Term>,
    ) -> Term {
        let cells = self.words / 2;
        let mut hp = self.hp.0.as_ptr();
        let mut tail = Term::NIL;
        for _ in 0..cells {
            let value = values
                .next_back()
                .expect("iterator matches the reservation");
            tail = cons_at(hp, value, tail);
            hp = hp.wrapping_add(2);
        }
        debug_assert!(values.next_back().is_none());
        tail
    }
}

/// Reserve uninitialized words via `HAlloc` without collecting the heap.
// Port of HAlloc in erts/emulator/beam/erl_vm.h, OTP-29.1.1.
#[inline(always)]
pub fn halloc_uninit(heap: &mut (impl HeapAlloc + ?Sized), words: usize) -> Uninit<'_> {
    heap.halloc(words)
}

impl Uninit<'_> {
    /// Write a positive bignum, producing digits in most-significant-first order.
    // Port of erts/emulator/beam/erl_bif_binary.c (do_decode_unsigned), OTP-29.1.1.
    pub fn make_pos_bignum_at(self, num_parts: usize, mut next_digit: impl FnMut() -> u64) -> Term {
        let words = num_parts.checked_add(1).expect("bignum header and digits");
        let hp = self.into_ptr(words);
        store_at(hp, make_pos_bignum_header(num_parts));
        for index in (1..=num_parts).rev() {
            store_at(hp.wrapping_add(index), next_digit());
        }
        Term::from_ptr(hp, 2)
    }

    /// Write `HEAP_BITSTRING(hp, src, offset, size)` into this reservation.
    // Port of erts/emulator/beam/erl_bits.h (HEAP_BITSTRING), OTP-29.1.1.
    pub fn write_heap_bitstring(self, src: &[u8], offset: usize, size: usize) -> Term {
        assert!(size <= 64 * 8);
        assert!(
            offset
                .checked_add(size)
                .is_some_and(|end| end.div_ceil(8) <= src.len())
        );
        let hp = self.into_ptr(crate::heap_bits_size(size));
        // SAFETY: the reservation covers header and payload; the source is a disjoint live slice.
        unsafe { write_heap_bitstring(hp, src.as_ptr(), offset, size) }
    }

    /// Extract a bit range into this reservation, sharing a BinRef for non-heap results.
    // Port of erts/emulator/beam/erl_bits.c (erts_build_sub_bitstring), OTP-29.1.1.
    #[inline]
    pub fn build_sub_bitstring(self, source: BinRef<'_>, offset: usize, size: usize) -> Term {
        assert!(offset <= source.bit_len && size <= source.bit_len - offset);
        let mut hp = self.into_ptr(crate::erts_extracted_bitstring_size(size));
        // SAFETY: the reservation covers the result and the caller bounds the requested
        // range in the live BinRef. Ranges larger than a heap bitstring have a binary owner.
        unsafe {
            erts_build_sub_bitstring(
                &mut hp,
                source.original.0 & 3,
                source.bin_ref(),
                source.base as *const u8,
                source.start_bit + offset,
                size,
            )
        }
    }

    /// Initialize the mutable SubBits of an active writable binary.
    // Port of erts/emulator/beam/erl_bits.c (erts_bs_append_checked), OTP-29.1.1.
    #[inline]
    pub fn writable_sub_bitstring(self, owner: Term, base: usize, size: usize) -> Term {
        erl_sub_bits_init(
            self.into_ptr(5),
            crate::bits::SUB_BITS_MUTABLE | crate::bits::SUB_BITS_VOLATILE,
            owner,
            base,
            0,
            size,
        )
    }

    // Port of erts/emulator/beam/erl_bits.c (erts_new_bitstring_refc, erts_shrink_binary_term),
    // OTP-29.1.1. HAlloc's original size stays in the header when the payload is shortened.
    pub(crate) fn fill_heap_bits(
        self,
        size: usize,
        fill: impl FnOnce(&mut [u8]) -> Result<usize, TermError>,
    ) -> Result<Term, TermError> {
        let hp = self.into_ptr(crate::heap_bits_size(size));
        init_heap_bits(hp, size);
        let count = size.div_ceil(8);
        let payload = hp.wrapping_add(2).cast::<u8>();
        // SAFETY: the private HAlloc block reserves count writable payload bytes after the header.
        unsafe { payload.write_bytes(0, count) };
        // SAFETY: the payload is initialized and remains exclusive to this builder.
        let destination = unsafe { std::slice::from_raw_parts_mut(payload, count) };
        let written = fill(destination)?;
        if written > size {
            return Err(TermError::BadArg);
        }
        store_at(hp.wrapping_add(1), written as u64);
        if !written.is_multiple_of(8) {
            destination[written / 8] &= 0xff << (8 - written % 8);
        }
        Ok(Term::from_ptr(hp, 2))
    }

    // Port of erts/emulator/beam/erl_bits.c (erts_build_sub_bitstring), OTP-29.1.1.
    pub(crate) fn build_refc_sub_bitstring(
        self,
        bin_ref: Term,
        base: *const u8,
        offset: usize,
        size: usize,
    ) -> Term {
        let hp = self.into_ptr(5);
        let flags = if crate::bits::binary_owner_is_writable(bin_ref) {
            crate::bits::SUB_BITS_VOLATILE
        } else {
            0
        };
        erl_sub_bits_init(hp, flags, bin_ref, base as usize, offset, size)
    }
}

/// Write a BinRef and SubBits with a null off-heap link in eight reserved words.
/// The caller links the BinRef or keeps the Binary live for the lifetime of the term.
// Port of erts/emulator/beam/erl_bits.c (erts_wrap_refc_bitstring), OTP-29.1.1.
impl Uninit<'_> {
    /// Write a BinRef and SubBits with a null off-heap link in eight reserved words.
    /// The caller keeps the Binary live for the lifetime of the term.
    pub fn wrap_refc_bitstring_at(
        self,
        binary: arinsal_alloc::raw::BinaryView<'_>,
        base: *const u8,
        offset: usize,
        size: usize,
    ) -> Term {
        let hp = self.into_ptr(8);
        // SAFETY: this reservation holds the eight words of the BinRef and SubBits.
        unsafe { wrap_refc_bitstring(hp, binary, base.addr(), offset, size) }
    }
}
