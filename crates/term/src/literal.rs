//! Shared literal virtual range and a copy's view of the collector's purge area.
//!
//! erts allocates literal blocks from `literal_alloc` carriers inside one 1-GiB
//! range. `erts_is_literal` checks that range; the literal-area collector owns
//! the area currently being purged and supplies a local view to each copy.
// Port of erts/emulator/beam/global.h:1568 (erts_is_literal) and
// global.h:1116 (INITIALIZE_LITERAL_PURGE_AREA), OTP-29.1.1.
use arinsal_alloc::mmap::literals_range;
use arinsal_alloc::typed::{ErtsAlcType, erts_alloc_enomem, erts_alloc_fnf, erts_free};
use std::num::NonZeroUsize;
use std::ptr::NonNull;

const LITERAL_AREA_HEADER_WORDS: usize = size_of::<ErtsLiteralArea>() / size_of::<u64>();

/// One stable chunk allocated inside the shared literal virtual range.
pub(crate) struct LiteralChunk {
    base: usize,
    words: usize,
}

impl LiteralChunk {
    pub(crate) fn as_ptr(&self) -> *mut u64 {
        (self.base as *mut u64).wrapping_add(LITERAL_AREA_HEADER_WORDS)
    }

    pub(crate) fn capacity(&self) -> usize {
        self.words
    }

    /// Zero the words `start..end` of the chunk. The chunk's memory is stable and owned by
    /// its heap, so the writes take no lock (erts hands out `literal_alloc` blocks the same way).
    pub(crate) fn initialize_words(&mut self, start: usize, end: usize) -> bool {
        if start > end || end > self.words {
            return false;
        }
        for index in start..end {
            crate::heap::store(self.as_ptr().wrapping_add(index), 0);
        }
        true
    }
}

/// A published `ErtsLiteralArea`: one allocator block containing the off-heap
/// head, the end pointer and the contiguous literal words.
// Port of erts/emulator/beam/global.h (ErtsLiteralArea), OTP-29.1.1.
#[repr(C)]
pub struct ErtsLiteralArea {
    off_heap: usize,
    end: usize,
    start: [u64; 0],
}

/// Unique ownership of an `ERTS_ALC_T_LITERAL` block before publication or after unlinking.
#[repr(transparent)]
pub struct LiteralAreaOwner(NonZeroUsize);

impl LiteralAreaOwner {
    // Port of erts/emulator/beam/jit/asm_load.c (beam_load_finish_emit), OTP-29.1.1.
    pub(crate) fn new(words: usize) -> Self {
        let bytes = size_of::<ErtsLiteralArea>() + words * size_of::<u64>();
        let base = erts_alloc_fnf(ErtsAlcType::LITERAL, bytes)
            .unwrap_or_else(|_| erts_alloc_enomem(ErtsAlcType::LITERAL, bytes));
        let chunk = initialize_chunk(base, words, bytes);
        #[cfg(any(feature = "validate-terms", debug_assertions, test))]
        crate::validate::note_stable_range(chunk.as_ptr() as usize, words * size_of::<u64>());
        Self::from_chunk(chunk, words, 0)
    }

    pub(crate) fn from_chunk(chunk: LiteralChunk, words: usize, off_heap: usize) -> Self {
        let end = chunk.as_ptr().wrapping_add(words) as u64;
        let mut area = Self(NonZeroUsize::new(chunk.base).unwrap());
        std::mem::forget(chunk);
        crate::raw::store(
            area.address() + std::mem::offset_of!(ErtsLiteralArea, end),
            end,
        );
        area.set_off_heap(off_heap);
        area
    }

    /// Address stored in `BeamCodeHeader.literal_area`.
    pub fn address(&self) -> usize {
        self.0.get()
    }

    /// Pointer to the allocator block's literal-area header.
    pub fn as_ptr(&self) -> *mut ErtsLiteralArea {
        self.address() as *mut ErtsLiteralArea
    }

    /// Give the block to a code header or to `erts_copy_literal_area`.
    pub fn into_raw(self) -> *mut ErtsLiteralArea {
        let pointer = self.as_ptr();
        std::mem::forget(self);
        pointer
    }

    pub(crate) fn from_raw(address: NonZeroUsize) -> Self {
        Self(address)
    }

    pub(crate) fn set_off_heap(&mut self, head: usize) {
        crate::raw::store(self.address(), head as u64);
    }
}

impl std::ops::Deref for LiteralAreaOwner {
    type Target = ErtsLiteralArea;

    fn deref(&self) -> &ErtsLiteralArea {
        crate::raw::owned_literal_area(self)
    }
}

impl ErtsLiteralArea {
    /// The half-open interval of initialized literal words.
    pub fn range(&self) -> (usize, usize) {
        (self.start.as_ptr().addr(), self.end)
    }

    /// The size of the literal interval in heap words.
    pub fn used_words(&self) -> usize {
        let (start, end) = self.range();
        (end - start) / size_of::<u64>()
    }

    pub(crate) fn off_heap(&self) -> usize {
        self.off_heap
    }
}

// Port of erts/emulator/beam/beam_load.c (erts_release_literal_area), OTP-29.1.1.
impl Drop for LiteralAreaOwner {
    fn drop(&mut self) {
        crate::gc::release_off_heap_chain(self.off_heap());
        #[cfg(any(feature = "validate-terms", debug_assertions, test))]
        crate::validate::forget_stable_range(self.range().0);
        erts_free(
            ErtsAlcType::LITERAL,
            NonNull::new(self.address() as *mut u8).unwrap(),
        );
    }
}

impl Drop for LiteralChunk {
    fn drop(&mut self) {
        erts_free(
            ErtsAlcType::LITERAL,
            std::ptr::NonNull::new(self.base as *mut u8).expect("live literal"),
        );
    }
}

pub(crate) fn allocate_chunk(words: usize) -> Option<LiteralChunk> {
    // Port of ERTS_LITERAL_AREA_ALLOC_SIZE, global.h:946-950, and erts_alloc of
    // ERTS_ALC_T_LITERAL in erl_bif_persistent.c:754, OTP-29.1.1.
    let payload_words = words.checked_add(LITERAL_AREA_HEADER_WORDS)?;
    let bytes = payload_words.checked_mul(std::mem::size_of::<u64>())?;
    let base = erts_alloc_fnf(ErtsAlcType::LITERAL, bytes).ok()?;
    Some(initialize_chunk(base, words, bytes))
}

fn initialize_chunk(base: NonNull<u8>, words: usize, bytes: usize) -> LiteralChunk {
    let header = base.as_ptr().cast::<u64>();
    crate::heap::store(header, 0);
    crate::heap::store(
        header.wrapping_add(1),
        base.as_ptr().wrapping_add(bytes) as u64,
    );
    LiteralChunk {
        base: base.as_ptr() as usize,
        words,
    }
}

/// The reserved literal range as `(start, end)`, or `(0, 0)` before any literal exists.
// Mirrors `erts_literals_start` and `erts_literals_size` in erl_alloc.h (OTP-29.1.1): a
// collection reads the globals once and tests every pointer against them.
#[inline(always)]
pub(crate) fn literal_area() -> (usize, usize) {
    let (start, size) = literals_range();
    (start, start + size)
}

#[inline(always)]
fn precise(address: usize) -> bool {
    // Port of erts/emulator/beam/erl_alloc.h:337-348 (`ErtsInArea`), OTP-29.1.1.
    let (start, size) = literals_range();
    address.wrapping_sub(start) < size
}

/// Whether `ptr` lies in the reserved literal range.
#[inline(always)]
pub(crate) fn is_literal_pointer(ptr: *const u64) -> bool {
    is_literal_address(ptr as usize)
}

/// `erts_is_literal` for an address: one range comparison (the empty tuple lives in the range).
// Port of erts/emulator/beam/erl_alloc.h:337 (`erts_is_in_literal_range`) and
// global.h:1572 (`erts_is_literal`), OTP-29.1.1.
#[inline(always)]
pub(crate) fn is_literal_address(address: usize) -> bool {
    precise(address)
}

/// One consistent view of the collector's purge interval during a copy: the
/// `ErtsLiteralArea *` that `ERTS_COPY_LITERAL_AREA()` reads, with no reference count.
#[derive(Clone, Copy)]
pub struct LiteralAreas {
    start: usize,
    bytes: usize,
}

impl LiteralAreas {
    /// Construct a copy-local view of the area published by the literal-area collector.
    ///
    /// Port of erts/emulator/beam/global.h:1116 (`INITIALIZE_LITERAL_PURGE_AREA`), OTP-29.1.1.
    pub fn from_purge_range(range: Option<(usize, usize)>) -> Self {
        range.map_or_else(Self::empty, |(start, end)| Self {
            start,
            bytes: end - start,
        })
    }

    /// A copy view used when no literal area is being purged.
    #[inline]
    pub fn empty() -> Self {
        Self { start: 0, bytes: 0 }
    }

    /// Whether this copy has an active literal purge area.
    #[inline]
    pub fn has_purge_area(&self) -> bool {
        self.start != 0
    }

    /// Whether this boxed object or cons belongs to the area being collected.
    pub fn contains(&self, term: crate::Term) -> bool {
        term.is_pointer() && self.in_purge_area((term.tagged_word() & !7) as usize)
    }

    /// Whether a copy keeps `term` by reference: it is a literal outside the purge area.
    // Port of erts/emulator/beam/copy.c:83-86 (`in_literal_purge_area`) and
    // copy.c:105 (`erts_is_literal(obj,ptr) && !in_literal_purge_area(ptr)`), OTP-29.1.1.
    // A null purge pointer makes the range test false, so only `erts_is_literal` runs.
    #[inline]
    pub fn keeps(&self, address: u64) -> bool {
        if !is_literal_address(address as usize) {
            return false;
        }
        !self.in_purge_area(address as usize)
    }

    /// Whether an address lies inside the literal collector's purge interval.
    #[inline(always)]
    pub(crate) fn in_purge_area(&self, address: usize) -> bool {
        address.wrapping_sub(self.start) < self.bytes
    }

    /// Whether `term`'s object lies in any literal area, including the purge area.
    // Port of erts/emulator/beam/global.h:1568 (`erts_is_literal`), OTP-29.1.1.
    pub fn is_literal(&self, address: u64) -> bool {
        is_literal_address(address as usize)
    }
}

/// Read the current literal purge view, or an empty view when no purge is active.
// Port of erts/emulator/beam/global.h (`INITIALIZE_LITERAL_PURGE_AREA`), OTP-29.1.1.
pub fn copy_literal_areas() -> LiteralAreas {
    let (start, bytes) = crate::raw::copy_literal_area();
    LiteralAreas { start, bytes }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::HeapAlloc;

    #[test]
    fn literal_chunks_share_the_reserved_range_and_keep_purge_tracking() {
        arinsal_alloc::typed::configure(1, 0).unwrap();
        let mut heap = crate::VecHeap::new_literal();
        let first = heap.alloc(1024).unwrap() as usize;
        heap.alloc(1025).unwrap();

        let (space_start, space_end) = literal_area();
        let ranges = heap.pointer_ranges();
        assert_eq!(ranges.len(), 2);
        for &(start, end) in &ranges {
            assert!(start >= space_start && end <= space_end);
            assert!(is_literal_address(start));
            assert!(is_literal_address(end - 1));
        }
        assert!(LiteralAreas::empty().keeps(first as u64));

        let literals = LiteralAreas::from_purge_range(ranges.first().copied());
        assert!(!literals.keeps(first as u64));
        assert!(LiteralAreas::empty().keeps(first as u64));

        drop(heap);
        assert!(is_literal_address(first));
        assert!(LiteralAreas::empty().is_literal(first as u64));
    }
}
