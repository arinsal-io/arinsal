//! Port of erts/emulator/beam/erl_process_dict.c and erl_process_dict.h, OTP-29.1.1.

use crate::Term;
use arinsal_alloc::typed::{AllocBlock, ErtsAlcType, erts_alloc, erts_free, erts_realloc};
use std::ptr::NonNull;

/// The fixed part of `ProcDict`. The first Eterm starts at `data`.
#[repr(C)]
pub struct ProcDictHeader {
    pub size_mask: u32,
    pub used_slots: u32,
    pub array_size: u32,
    pub split_position: u32,
    pub num_elements: usize,
    data: [Term; 0],
}

/// The process's owning pointer to a single variable-length dictionary block.
/// `ProcDict *`: `p->dictionary` holds it in struct process.
#[repr(transparent)]
pub struct ProcDict(NonNull<ProcDictHeader>);

const DATA_OFFSET: usize = std::mem::offset_of!(ProcDictHeader, data);
const _: () = assert!(size_of::<Option<ProcDict>>() == size_of::<usize>());

impl ProcDict {
    /// `PD_SZ2BYTES` for the inline buckets, including the fixed header.
    fn bytes(size: u32) -> usize {
        DATA_OFFSET + size as usize * size_of::<Term>()
    }

    // Port of ensure_array_size (initial allocation) and pd_hash_put (initial fields).
    pub fn new(initial_size: u32, array_size: u32) -> Self {
        let bytes = Self::bytes(array_size);
        let pointer = erts_alloc(ErtsAlcType::PROC_DICT, bytes).cast::<ProcDictHeader>();
        let mut dict = Self(pointer);
        // SAFETY: this is a fresh aligned allocation of bytes covering the header and array.
        unsafe {
            pointer.as_ptr().write(ProcDictHeader {
                size_mask: initial_size.wrapping_mul(2).wrapping_sub(1),
                used_slots: initial_size,
                array_size,
                split_position: 0,
                num_elements: 0,
                data: [],
            });
        }
        dict.initialize_buckets(0, array_size);
        dict
    }

    fn data(&self) -> *mut Term {
        self.0
            .as_ptr()
            .cast::<u8>()
            .wrapping_add(DATA_OFFSET)
            .cast()
    }

    fn initialize_buckets(&mut self, start: u32, end: u32) {
        let data = self.data();
        for index in start..end {
            // SAFETY: this range was just allocated (or extended) and belongs to this process.
            let bucket = unsafe { data.add(index as usize) };
            // SAFETY: the process owns this bucket and has not published it.
            unsafe { bucket.write(Term::NIL) };
        }
    }

    // Port of ensure_array_size (extension) and array_shrink.
    pub fn resize(&mut self, size: u32) {
        let old_size = self.header().array_size;
        let new_bytes = Self::bytes(size);
        self.0 = erts_realloc(ErtsAlcType::PROC_DICT, self.0.cast(), new_bytes).cast();
        self.initialize_buckets(old_size, size);
        self.header_mut().array_size = size;
    }

    #[inline]
    pub fn header(&self) -> &ProcDictHeader {
        // SAFETY: this pointer owns a live, initialized header for the borrow.
        unsafe { self.0.as_ref() }
    }

    #[inline]
    pub fn header_mut(&mut self) -> &mut ProcDictHeader {
        // SAFETY: the process owns the header exclusively during this borrow.
        unsafe { self.0.as_mut() }
    }

    /// The live term range (`ERTS_PD_START`/`ERTS_PD_SIZE`).
    #[inline]
    pub fn buckets(&self) -> &[Term] {
        // SAFETY: all used slots lie in the initialized tail of the allocation.
        unsafe { std::slice::from_raw_parts(self.data(), self.header().used_slots as usize) }
    }

    /// The live term range, rewritten in place by GC.
    #[inline]
    pub fn buckets_mut(&mut self) -> &mut [Term] {
        // SAFETY: all used slots lie in the initialized tail, owned exclusively by the process.
        unsafe { std::slice::from_raw_parts_mut(self.data(), self.header().used_slots as usize) }
    }

    #[inline]
    pub fn set_bucket(&mut self, index: usize, term: Term) {
        debug_assert!(index < self.header().array_size as usize);
        // SAFETY: index is in the array, including the spare slot written after reducing usedSlots.
        let bucket = unsafe { self.data().add(index) };
        // SAFETY: the process owns this bucket exclusively.
        unsafe { bucket.write(term) };
    }

    /// `erts_dicts_mem_size` counts the complete allocation, including unused buckets.
    pub fn memory_bytes(&self) -> usize {
        Self::bytes(self.header().array_size)
    }
}

impl Drop for ProcDict {
    // Port of erl_process_dict.c (pd_hash_erase_all), OTP-29.1.1.
    fn drop(&mut self) {
        erts_free(ErtsAlcType::PROC_DICT, self.0.cast());
    }
}

/// Read `tuple_val(tuple)[1..=2]` for a dictionary-owned pair.
#[inline]
pub fn pair(tuple: Term) -> (Term, Term) {
    debug_assert_eq!(crate::erl_term::tuple_arity(tuple), Some(2));
    // SAFETY: a dictionary bucket tuple is live for this lookup.
    let header = unsafe { tuple.raw_ptr() }.cast::<Term>();
    // SAFETY: the arity-two tuple has payload words after its header.
    let payload = unsafe { header.add(1) }.cast::<[Term; 2]>();
    // SAFETY: the live bucket tuple has two initialized payload words on the process heap.
    let [key, value] = unsafe { payload.read() };
    (key, value)
}

/// Read `CAR` and `CDR` of a dictionary-owned cons cell.
#[inline]
pub fn cons(cell: Term) -> (Term, Term) {
    debug_assert_eq!(cell.tagged_word() & 3, 1);
    // SAFETY: dictionary traversal keeps the tagged cons live.
    let pair = unsafe { cell.raw_ptr() }.cast::<[Term; 2]>();
    // SAFETY: a live dictionary cons addresses two initialized term words.
    let [car, cdr] = unsafe { pair.read() };
    (car, cdr)
}

// Port of pd_hash_put's destructive immediate assignment.
#[inline]
pub fn set_value(tuple: Term, value: Term) {
    debug_assert!(value.is_immed());
    // SAFETY: the dictionary owns the live pair.
    let header = unsafe { tuple.raw_ptr() }.cast_mut().cast::<Term>();
    // SAFETY: the value is the second payload word of the pair.
    let slot = unsafe { header.add(2) };
    // SAFETY: no result shares this dictionary-private tuple, and an immediate cannot point
    // from an old tuple to the young heap.
    unsafe { slot.write(value) };
}

// Port of the destructive unlink in pd_hash_put and pd_hash_erase.
#[inline]
pub fn set_cdr(cell: Term, next: Term) {
    // SAFETY: the dictionary owns the live tagged cons.
    let pair = unsafe { cell.raw_ptr() }.cast_mut().cast::<Term>();
    // SAFETY: the CDR is the second word of that cons.
    let cdr = unsafe { pair.add(1) };
    // SAFETY: the dictionary owns the live cell and next is its successor's original CDR.
    unsafe { cdr.write(next) };
}

// Port of erts_dictionary_copy's ERTS_ALC_T_TMP sizing array.
pub fn copy_sizes(count: usize, mut sizes: impl Iterator<Item = usize>) -> AllocBlock {
    let mut block = AllocBlock::new(ErtsAlcType::TMP, count);
    let base = block.as_mut_ptr();
    for index in 0..count {
        let size = sizes.next().expect("dictionary tuple count");
        // SAFETY: index addresses a reserved word of this temporary sizing array.
        let slot = unsafe { base.add(index) };
        // SAFETY: the temporary sizing array is exclusively owned.
        unsafe { slot.write(size as u64) };
    }
    block
}
