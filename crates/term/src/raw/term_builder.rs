//! `TermBuilder` writers that need raw heap access: the `term_to_iovec` list and ETS binary and magic-ref decode.
//!
//! Port of erts/emulator/beam/external.c (`erts_term_to_binary_int`) and erl_nif.c, OTP-29.1.1.

use super::bin_ref::HEADER_BIN_REF;
use super::bin_ref::HEADER_SUB_BITS;
use super::bitstring::erl_sub_bits_init;
use super::bitstring::write_heap_bitstring;
use super::boxed::boxed_header;
use super::boxed::boxed_word;
use super::{cons_at, store_at};
use crate::{HeapAlloc, Term};

impl<H: HeapAlloc + ?Sized> crate::TermBuilder<'_, H> {
    /// Build the `term_to_iovec` result list from the used slots in reverse order.
    ///
    /// The encoder supplies at most `count` slots and retains the source bitstrings.
    // Port of erts/emulator/beam/external.c (erts_term_to_binary_int, return_normal), OTP-29.1.1.
    pub fn iovec_list(
        &mut self,
        result_bin: crate::RefcBinary,
        segments: impl Iterator<Item = crate::IovecSegment>,
        count: usize,
    ) -> Term {
        const BIN_REF_SIZE: usize = 3;
        const SUB_BITS_SIZE: usize = 5;
        let words = (2 + SUB_BITS_SIZE) * count + BIN_REF_SIZE;
        let result_ref = self.heap.alloc_halloc(words);
        let hp_end = result_ref.wrapping_add(words);
        let base = result_bin.as_ptr() as usize;
        let overhead = (result_bin.len() / 8) as u64;
        let result_bin = result_bin.into_reference();

        // Link the speculative BinRef only if the list needs a slice of this Binary.
        store_at(result_ref, HEADER_BIN_REF);
        store_at(result_ref.wrapping_add(1), result_bin.header_ptr() as u64);
        let mut hp = result_ref.wrapping_add(BIN_REF_SIZE);
        let mut result = Term::NIL;
        let mut referenced_cbin = false;
        for segment in segments {
            let segment = match segment {
                crate::IovecSegment::Term { term, len } => {
                    debug_assert_eq!(boxed_header(term), Some(HEADER_SUB_BITS));
                    let start = boxed_word(term, 2);
                    let end = boxed_word(term, 3);
                    if (len * 8) as u64 != end - start {
                        // SAFETY: the encoder supplies a live ErlSubBits.
                        let source = unsafe { term.raw_ptr() };
                        // SAFETY: the disjoint HAlloc slot has room for a copy of that ErlSubBits.
                        unsafe { std::ptr::copy_nonoverlapping(source, hp, SUB_BITS_SIZE) };
                        store_at(hp.wrapping_add(3), start + (len * 8) as u64);
                        let term = Term::from_ptr(hp, 2);
                        hp = hp.wrapping_add(SUB_BITS_SIZE);
                        term
                    } else {
                        term
                    }
                }
                crate::IovecSegment::Own { offset, len } => {
                    let term = erl_sub_bits_init(
                        hp,
                        0,
                        Term::from_ptr(result_ref, 2),
                        base,
                        offset * 8,
                        len * 8,
                    );
                    hp = hp.wrapping_add(SUB_BITS_SIZE);
                    referenced_cbin = true;
                    term
                }
            };
            result = cons_at(hp, segment, result);
            hp = hp.wrapping_add(2);
        }
        assert!(hp <= hp_end);
        self.heap.hrelease(hp_end, hp);
        if referenced_cbin {
            self.heap
                .link_bin_ref(result_ref, false, overhead, Some(result_bin));
        }
        result
    }

    /// Retain the Binary through the next collection and return any trailing reserved words.
    // Port of erts/emulator/beam/erl_nif.c (enif_make_binary, fill_iovec_with_slice), OTP-29.1.1.
    pub fn dummy_bin_ref(&mut self, owner: crate::OwnedBinaryRef, extra_words: usize) -> *mut u64 {
        let overhead = (owner.capacity().expect("live Binary") / 8) as u64;
        let hp = self.heap.alloc_halloc(3 + extra_words);
        store_at(hp, HEADER_BIN_REF);
        store_at(hp.wrapping_add(1), owner.header_ptr() as u64);
        self.heap.link_bin_ref(hp, false, overhead, Some(owner));
        hp.wrapping_add(3)
    }

    /// Copy a small NIF binary to the heap and retain its original storage in a dummy BinRef.
    // Port of erts/emulator/beam/erl_nif.c (enif_make_binary), OTP-29.1.1.
    pub fn heap_bits_with_dummy_bin_ref(
        &mut self,
        owner: crate::OwnedBinaryRef,
        bytes: &[u8],
    ) -> Term {
        let size = bytes.len() * 8;
        let hp = self.dummy_bin_ref(owner, crate::heap_bits_size(size));
        // SAFETY: the allocation reserves the HeapBits after the BinRef, disjoint from bytes.
        unsafe { write_heap_bitstring(hp, bytes.as_ptr(), 0, size) }
    }

    /// Construct an external pid and transfer its node reference to the off-heap chain.
    // Port of erts/emulator/beam/external.c (dec_pid), OTP-29.1.1.
    pub fn external_pid(&mut self, node: crate::Node, index: u32, serial: u32) -> Term {
        let hp = self.heap.alloc_halloc(4);
        store_at(hp, (3 << 6) | crate::EXTERNAL_PID);
        store_at(
            hp.wrapping_add(3),
            u64::from(index) | (u64::from(serial) << 32),
        );
        self.heap.link_node(hp, node);
        Term::from_ptr(hp, 2)
    }

    /// Construct an external port and transfer its node reference to the off-heap chain.
    // Port of erts/emulator/beam/external.c (dec_term, V4_PORT_EXT), OTP-29.1.1.
    pub fn external_port(&mut self, node: crate::Node, id: u64) -> Term {
        let hp = self.heap.alloc_halloc(4);
        store_at(hp, (3 << 6) | crate::EXTERNAL_PORT);
        store_at(hp.wrapping_add(3), id);
        self.heap.link_node(hp, node);
        Term::from_ptr(hp, 2)
    }

    /// Construct an external reference with a 32-bit count followed by its reference numbers.
    // Port of erts/emulator/beam/external.c (dec_term, NEWER_REFERENCE_EXT), OTP-29.1.1.
    pub fn external_ref(&mut self, node: crate::Node, ids: &[u32]) -> Term {
        debug_assert!((1..=5).contains(&ids.len()));
        let words = 4 + ids.len() / 2;
        let hp = self.heap.alloc_halloc(words);
        store_at(hp, (((words - 1) as u64) << 6) | crate::EXTERNAL_REF);
        self.heap.link_node(hp, node);
        let count = u32::try_from(ids.len()).unwrap();
        let data = hp.wrapping_add(3).cast::<u32>();
        // SAFETY: the reserved payload starts with one Uint32 for the count.
        unsafe { data.write(count) };
        let numbers = data.wrapping_add(1);
        // SAFETY: the new payload has space for all ids, disjoint from the source.
        unsafe { std::ptr::copy_nonoverlapping(ids.as_ptr(), numbers, ids.len()) };
        if ids.len().is_multiple_of(2) {
            // SAFETY: with this count, heap word alignment leaves one trailing Uint32.
            unsafe { numbers.wrapping_add(ids.len()).write(0) };
        }
        Term::from_ptr(hp, 2)
    }
}

/// Reconstruct an ETS bitstring with an aligned SubBits and BinRef in the destination heap.
///
/// # Safety
/// The byte records must come from a live compressed ETS field, whose BinRef retains the
/// binary and, for a slice, keeps the SubBits base address valid.
// Port of erts/emulator/beam/external.c (dec_term, [BIT_]BINARY_INTERNAL_REF), OTP-29.1.1.
pub unsafe fn decode_ets_binary<H: crate::HeapAlloc + ?Sized>(
    heap: &mut H,
    sub_bits: Option<&[u8]>,
    bin_ref: &[u8],
) -> Term {
    let binary = u64::from_ne_bytes(bin_ref[8..16].try_into().unwrap()) as *const u64;
    // SAFETY: the encoded BinRef retains the Binary while we take a count for the copy.
    let owner = unsafe { arinsal_alloc::raw::OwnedBinaryRef::inc_from_header(binary) };
    let capacity = owner.capacity().expect("live Binary");
    let hp = heap.alloc_halloc(8);
    let br = hp.wrapping_add(5);
    let br_term = Term::from_ptr(br, 2);
    store_at(br, u64::from_ne_bytes(bin_ref[..8].try_into().unwrap()));
    store_at(br.wrapping_add(1), binary as u64);
    let result = if let Some(sub) = sub_bits {
        // SAFETY: sub holds the stored ErlSubBits and hp starts its disjoint, aligned copy.
        unsafe {
            std::ptr::copy_nonoverlapping(sub.as_ptr(), hp.cast::<u8>(), 5 * size_of::<u64>())
        };
        store_at(hp.wrapping_add(4), br_term.bits());
        Term::from_ptr(hp, 2)
    } else {
        erl_sub_bits_init(
            hp,
            0,
            br_term,
            owner.payload_ptr() as usize,
            0,
            capacity * 8,
        )
    };
    heap.link_bin_ref(br, false, (capacity / 8) as u64, Some(owner));
    result
}

/// Reconstruct an ETS magic reference on the destination off-heap chain.
///
/// # Safety
/// The byte record must come from a live compressed ETS field that owns its magic binary.
// Port of erts/emulator/beam/external.c (dec_term, MAGIC_REF_INTERNAL_REF), OTP-29.1.1.
pub unsafe fn decode_ets_magic_ref<H: crate::HeapAlloc + ?Sized>(
    heap: &mut H,
    thing: &[u8],
) -> Term {
    let binary = u64::from_ne_bytes(thing[8..16].try_into().unwrap());
    let owner = crate::MagicBin::thing_owner(binary, true);
    let hp = heap.alloc_halloc(3);
    store_at(hp, u64::from_ne_bytes(thing[..8].try_into().unwrap()));
    store_at(hp.wrapping_add(1), binary);
    heap.link_magic_ref(hp, owner);
    Term::from_ptr(hp, 2)
}
