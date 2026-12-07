//! The `erts_alloc(ERTS_ALC_T_PREPARED_CODE, count * sizeof(entries[0]))` arrays of a
//! `BeamFile` (beam_file.c) and the boxed literal heaps of its literal tables. All `unsafe` of
//! the crate lives here; the tables hold an [`Entries`] next to their count and read it through
//! the safe accessors below.

use arinsal_alloc::typed::{
    ErtsAlcType, erts_alloc_enomem, erts_alloc_fnf, erts_free, erts_realloc, erts_realloc_enomem,
};
use arinsal_term::VecHeap;
use std::marker::PhantomData;
use std::ptr::{self, NonNull};

/// The `entries` pointer of a `BeamFile` table: null, or an `ERTS_ALC_T_PREPARED_CODE` block
/// of initialized `T`s. The table it belongs to keeps the number of entries.
#[repr(transparent)]
pub struct Entries<T: Copy>(*mut T, PhantomData<T>);

impl<T: Copy> Entries<T> {
    /// The pointer of a table that has not been allocated (`sys_memset(beam, 0, ...)`).
    pub(crate) const NULL: Self = Self(ptr::null_mut(), PhantomData);

    /// `erts_alloc(ERTS_ALC_T_PREPARED_CODE, count * sizeof(T))`, every entry set to `fill`.
    pub(crate) fn alloc(count: usize, fill: T) -> Self {
        let bytes = count.max(1) * size_of::<T>();
        let block = erts_alloc_fnf(ErtsAlcType::PREPARED_CODE, bytes)
            .unwrap_or_else(|_| erts_alloc_enomem(ErtsAlcType::PREPARED_CODE, bytes))
            .cast::<T>();
        debug_assert!(block.as_ptr().is_aligned());
        for index in 0..count {
            // SAFETY: `block` has room for `count` entries; `index < count`.
            unsafe { block.as_ptr().add(index).write(fill) };
        }
        Self(block.as_ptr(), PhantomData)
    }

    /// `erts_realloc` from `old` to `new` entries; the entries after `old` are set to `fill`.
    pub(crate) fn realloc(&mut self, old: usize, new: usize, fill: T) {
        let Some(block) = NonNull::new(self.0) else {
            *self = Self::alloc(new, fill);
            return;
        };
        let (old_bytes, new_bytes) = (old.max(1) * size_of::<T>(), new.max(1) * size_of::<T>());
        let block = erts_realloc(
            ErtsAlcType::PREPARED_CODE,
            block.cast::<u8>(),
            old_bytes,
            new_bytes,
        )
        .unwrap_or_else(|_| erts_realloc_enomem(ErtsAlcType::PREPARED_CODE, new_bytes))
        .cast::<T>();
        for index in old..new {
            // SAFETY: the block has room for `new` entries; `index < new`.
            unsafe { block.as_ptr().add(index).write(fill) };
        }
        self.0 = block.as_ptr();
    }

    /// Whether the table was not allocated.
    pub(crate) fn is_null(&self) -> bool {
        self.0.is_null()
    }

    /// `entries[0..count]`. `count` is at most the number of entries the table was allocated
    /// (or reallocated) with; an unallocated table has none.
    pub(crate) fn get(&self, count: usize) -> &[T] {
        if self.0.is_null() || count == 0 {
            return &[];
        }
        // SAFETY: `self.0` is a live block of at least `count` initialized entries (the owner
        // passes its own count, which never exceeds what was allocated).
        unsafe { std::slice::from_raw_parts(self.0, count) }
    }

    /// `entries[0..count]` for writing.
    pub(crate) fn get_mut(&mut self, count: usize) -> &mut [T] {
        if self.0.is_null() || count == 0 {
            return &mut [];
        }
        // SAFETY: as in `get`; `&mut self` makes the access exclusive.
        unsafe { std::slice::from_raw_parts_mut(self.0, count) }
    }

    /// The address of `entries[index]`, for a `BeamFile_DebugItem::first` pointer.
    pub(crate) fn at(&self, index: usize) -> *const T {
        self.0.wrapping_add(index)
    }

    /// The index of `at` in this table (`at - entries`).
    pub(crate) fn index_of(&self, at: *const T) -> usize {
        (at as usize - self.0 as usize) / size_of::<T>()
    }

    /// `erts_free(ERTS_ALC_T_PREPARED_CODE, entries); entries = NULL;`
    pub(crate) fn free(&mut self) {
        if let Some(block) = NonNull::new(std::mem::replace(&mut self.0, ptr::null_mut())) {
            erts_free(ErtsAlcType::PREPARED_CODE, block.cast::<u8>());
        }
    }
}

/// The `heap_fragments` of a `BeamFile_LiteralEntry`: the heap one literal was built on, null
/// when the literal needs no heap.
#[repr(transparent)]
#[derive(Clone, Copy)]
pub struct LiteralHeap(*mut VecHeap);

impl LiteralHeap {
    /// No heap.
    pub(crate) const NULL: Self = Self(ptr::null_mut());

    /// Takes ownership of `heap`.
    pub(crate) fn new(heap: VecHeap) -> Self {
        Self(Box::into_raw(Box::new(heap)))
    }

    /// The heap, `None` for a literal without one.
    pub(crate) fn get_mut(&mut self) -> Option<&mut VecHeap> {
        // SAFETY: a non-null pointer came from `Box::into_raw` in `new` and is not freed until
        // `free`; the entry holding it is borrowed exclusively.
        unsafe { self.0.as_mut() }
    }

    /// `free_literal_fragment`: drops the heap.
    pub(crate) fn free(&mut self) {
        let heap = std::mem::replace(&mut self.0, ptr::null_mut());
        if !heap.is_null() {
            // SAFETY: `heap` came from `Box::into_raw` in `new` and is freed once.
            drop(unsafe { Box::from_raw(heap) });
        }
    }
}

// SAFETY: a `BeamFile` owns its tables; its other pointers (`iff.data`, the code and data-only
// chunks, `BeamFile_DebugItem::first`) are only addresses, read through `DataChunk::slice` from
// the caller's bytes or compared with the table they point into.
unsafe impl Send for crate::BeamFile {}
// SAFETY: shared access only reads.
unsafe impl Sync for crate::BeamFile {}
