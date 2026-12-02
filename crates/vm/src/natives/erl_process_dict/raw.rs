//! Port of erts/emulator/beam/erl_process_dict.c and erl_process_dict.h, OTP-29.1.1.

use arinsal_alloc::typed::{
    AllocBlock, ErtsAlcType, erts_alloc_enomem, erts_alloc_fnf, erts_free, erts_realloc,
    erts_realloc_enomem,
};
use arinsal_term::Term;
use std::ptr::NonNull;

/// The fixed part of `ProcDict`. The first Eterm starts at `data`.
#[repr(C)]
pub(super) struct ProcDictHeader {
    pub(super) size_mask: u32,
    pub(super) used_slots: u32,
    pub(super) array_size: u32,
    pub(super) split_position: u32,
    pub(super) num_elements: usize,
    data: [Term; 0],
}

/// The process's owning pointer to a single variable-length dictionary block.
#[repr(transparent)]
pub(crate) struct ProcDict(NonNull<ProcDictHeader>);

const DATA_OFFSET: usize = std::mem::offset_of!(ProcDictHeader, data);
const _: () = assert!(size_of::<Option<ProcDict>>() == size_of::<usize>());

impl ProcDict {
    /// `PD_SZ2BYTES` for the inline buckets, including the fixed header.
    fn bytes(size: u32) -> usize {
        DATA_OFFSET + size as usize * size_of::<Term>()
    }

    // Port of ensure_array_size (initial allocation) and pd_hash_put (initial fields).
    pub(super) fn new(initial_size: u32, array_size: u32) -> Self {
        let bytes = Self::bytes(array_size);
        let pointer = erts_alloc_fnf(ErtsAlcType::PROC_DICT, bytes)
            .unwrap_or_else(|_| erts_alloc_enomem(ErtsAlcType::PROC_DICT, bytes))
            .cast::<ProcDictHeader>();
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
            unsafe { data.add(index as usize).write(Term::NIL) };
        }
    }

    // Port of ensure_array_size (extension) and array_shrink.
    pub(super) fn resize(&mut self, size: u32) {
        let old_size = self.header().array_size;
        let new_bytes = Self::bytes(size);
        self.0 = erts_realloc(
            ErtsAlcType::PROC_DICT,
            self.0.cast(),
            Self::bytes(old_size),
            new_bytes,
        )
        .unwrap_or_else(|_| erts_realloc_enomem(ErtsAlcType::PROC_DICT, new_bytes))
        .cast();
        self.initialize_buckets(old_size, size);
        self.header_mut().array_size = size;
    }

    #[inline]
    pub(super) fn header(&self) -> &ProcDictHeader {
        // SAFETY: this pointer owns a live, initialized header for the borrow.
        unsafe { self.0.as_ref() }
    }

    #[inline]
    pub(super) fn header_mut(&mut self) -> &mut ProcDictHeader {
        // SAFETY: the process owns the header exclusively during this borrow.
        unsafe { self.0.as_mut() }
    }

    /// The live term range (`ERTS_PD_START`/`ERTS_PD_SIZE`).
    #[inline]
    pub(crate) fn buckets(&self) -> &[Term] {
        // SAFETY: all used slots lie in the initialized tail of the allocation.
        unsafe { std::slice::from_raw_parts(self.data(), self.header().used_slots as usize) }
    }

    /// The live term range, rewritten in place by GC.
    #[inline]
    pub(crate) fn buckets_mut(&mut self) -> &mut [Term] {
        // SAFETY: all used slots lie in the initialized tail, owned exclusively by the process.
        unsafe { std::slice::from_raw_parts_mut(self.data(), self.header().used_slots as usize) }
    }

    #[inline]
    pub(super) fn set_bucket(&mut self, index: usize, term: Term) {
        debug_assert!(index < self.header().array_size as usize);
        // SAFETY: index is in the array, including the spare slot written after reducing usedSlots.
        unsafe { self.data().add(index).write(term) };
    }

    /// `erts_dicts_mem_size` counts the complete allocation, including unused buckets.
    pub(crate) fn memory_bytes(&self) -> usize {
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
pub(super) fn pair(tuple: Term) -> (Term, Term) {
    debug_assert_eq!(arinsal_term::erl_term::tuple_arity(tuple), Some(2));
    // SAFETY: the live bucket tuple has two initialized payload words on the process heap.
    let [key, value] = unsafe {
        tuple
            .raw_ptr()
            .cast::<Term>()
            .add(1)
            .cast::<[Term; 2]>()
            .read()
    };
    (key, value)
}

/// Read `CAR` and `CDR` of a dictionary-owned cons cell.
#[inline]
pub(super) fn cons(cell: Term) -> (Term, Term) {
    debug_assert_eq!(cell.tagged_word() & 3, 1);
    // SAFETY: a live dictionary cons addresses two initialized term words.
    let [car, cdr] = unsafe { cell.raw_ptr().cast::<[Term; 2]>().read() };
    (car, cdr)
}

// Port of pd_hash_put's destructive immediate assignment.
#[inline]
pub(super) fn set_value(tuple: Term, value: Term) {
    debug_assert!(value.is_immed());
    // SAFETY: no result shares this dictionary-private tuple, and an immediate cannot point
    // from an old tuple to the young heap.
    unsafe {
        tuple
            .raw_ptr()
            .cast_mut()
            .cast::<Term>()
            .add(2)
            .write(value)
    };
}

// Port of the destructive unlink in pd_hash_put and pd_hash_erase.
#[inline]
pub(super) fn set_cdr(cell: Term, next: Term) {
    // SAFETY: the dictionary owns the live cell and next is its successor's original CDR.
    unsafe { cell.raw_ptr().cast_mut().cast::<Term>().add(1).write(next) };
}

// Port of erts_dictionary_copy's ERTS_ALC_T_TMP sizing array.
pub(super) fn copy_sizes(count: usize, mut sizes: impl Iterator<Item = usize>) -> AllocBlock {
    let mut block = AllocBlock::new(ErtsAlcType::TMP, count)
        .unwrap_or_else(|_| erts_alloc_enomem(ErtsAlcType::TMP, count * size_of::<usize>()));
    let base = block.as_mut_ptr();
    for index in 0..count {
        let size = sizes.next().expect("dictionary tuple count");
        // SAFETY: index addresses a reserved word of this temporary sizing array.
        unsafe { base.add(index).write(size as u64) };
    }
    block
}
