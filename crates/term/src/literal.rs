//! Shared literal virtual range and a copy's view of the collector's purge area.
//!
//! erts allocates literal blocks from `literal_alloc` carriers inside one 1-GiB
//! range. `erts_is_literal` checks that range; the literal-area collector owns
//! the area currently being purged and supplies a local view to each copy.
// Port of erts/emulator/beam/global.h:1568 (erts_is_literal) and
// global.h:1116 (INITIALIZE_LITERAL_PURGE_AREA), OTP-29.1.1.
use arinsal_alloc::alloc_util::{AllocUtil, Allocation};
use arinsal_alloc::raw::RawRegion;
use std::sync::{Arc, Mutex, OnceLock};

const LITERAL_VIRTUAL_AREA_SIZE: usize = 1024 * 1024 * 1024;
const LITERAL_AREA_HEADER_WORDS: usize = 2;

struct LiteralArena {
    start: usize,
    end: usize,
    allocator: Mutex<AllocUtil>,
}

impl LiteralArena {
    fn new() -> Result<Self, arinsal_alloc::raw::MapError> {
        // Port of erts/emulator/sys/common/erl_mmap.h:99 and erl_mmap.c:2447-2449,
        // OTP-29.1.1: every literal allocation occupies this one 1-GiB virtual range.
        let region = RawRegion::map(LITERAL_VIRTUAL_AREA_SIZE)?;
        let start = region.as_ptr() as usize;
        let end = start + region.len();
        Ok(Self {
            start,
            end,
            allocator: Mutex::new(AllocUtil::new_literal_alloc(region)),
        })
    }

    fn allocate(&self, words: usize) -> Option<LiteralChunk> {
        // Port of ERTS_LITERAL_AREA_ALLOC_SIZE, global.h:946-950, and the
        // persistent_term allocation, erl_bif_persistent.c:754, OTP-29.1.1.
        let payload_words = words.checked_add(LITERAL_AREA_HEADER_WORDS)?;
        let bytes = payload_words.checked_mul(std::mem::size_of::<u64>())?;
        let mut allocator = self.allocator.lock().expect("literal allocator poisoned");
        let allocation = allocator.alloc(bytes).ok()?;
        let base = allocator.allocation_ptr(allocation).ok()? as usize;
        let end = base.checked_add(bytes)?;
        let header = allocator.allocation_bytes_mut(allocation).ok()?;
        header.get_mut(..8)?.fill(0);
        header.get_mut(8..16)?.copy_from_slice(&end.to_ne_bytes());
        Some(LiteralChunk {
            allocation,
            base,
            words,
        })
    }
}

fn arena() -> Option<&'static LiteralArena> {
    static ARENA: OnceLock<Option<LiteralArena>> = OnceLock::new();
    ARENA.get_or_init(|| LiteralArena::new().ok()).as_ref()
}

/// One stable chunk allocated inside the shared literal virtual range.
pub(crate) struct LiteralChunk {
    allocation: Allocation,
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

impl Drop for LiteralChunk {
    fn drop(&mut self) {
        let Some(arena) = arena() else { return };
        arena
            .allocator
            .lock()
            .expect("literal allocator poisoned")
            .free(self.allocation)
            .expect("live literal allocation");
    }
}

pub(crate) fn allocate_chunk(words: usize) -> Option<LiteralChunk> {
    arena()?.allocate(words)
}

/// The reserved literal range as `(start, end)`, or `(0, 0)` before any literal exists.
// Mirrors `erts_literals_start` and `erts_literals_size` in erl_alloc.h (OTP-29.1.1): a
// collection reads the globals once and tests every pointer against them.
#[inline]
pub(crate) fn literal_area() -> (usize, usize) {
    arena().map_or((0, 0), |arena| (arena.start, arena.end))
}

fn precise(address: usize) -> bool {
    // Port of erts/emulator/beam/erl_alloc.h:337-348 (`ErtsInArea`), OTP-29.1.1.
    arena().is_some_and(|arena| address.wrapping_sub(arena.start) < arena.end - arena.start)
}

/// Whether `ptr` lies in the reserved literal range.
pub(crate) fn is_literal_pointer(ptr: *const u64) -> bool {
    is_literal_address(ptr as usize)
}

/// `erts_is_literal` for an address: one range comparison (the empty tuple lives in the range).
// Port of erts/emulator/beam/erl_alloc.h:337 (`erts_is_in_literal_range`) and
// global.h:1572 (`erts_is_literal`), OTP-29.1.1.
#[inline]
pub(crate) fn is_literal_address(address: usize) -> bool {
    precise(address)
}

fn contains(ranges: &[(usize, usize)], address: usize) -> bool {
    ranges
        .iter()
        .any(|&(start, end)| start <= address && address < end)
}

/// One consistent view of the collector's purge ranges during a copy: the
/// `ErtsLiteralArea *` that `ERTS_COPY_LITERAL_AREA()` reads, with no reference count.
#[derive(Clone, Copy)]
pub struct LiteralAreas<'a> {
    ranges: Option<&'a [(usize, usize)]>,
}

impl<'a> LiteralAreas<'a> {
    /// Construct a copy-local view of the area published by the literal-area collector.
    ///
    /// Port of erts/emulator/beam/global.h:1116 (`INITIALIZE_LITERAL_PURGE_AREA`), OTP-29.1.1.
    pub fn from_purge_ranges(ranges: &'a [(usize, usize)]) -> Self {
        Self {
            ranges: (!ranges.is_empty()).then_some(ranges),
        }
    }

    /// A copy view used when no literal area is being purged.
    #[inline]
    pub fn empty() -> Self {
        Self { ranges: None }
    }

    /// Whether this copy has an active literal purge area.
    #[inline]
    pub fn has_purge_area(&self) -> bool {
        self.ranges.is_some()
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
        self.ranges
            .is_none_or(|ranges| !contains(ranges, address as usize))
    }

    /// Whether an address lies inside the literal collector's purge ranges.
    #[inline(always)]
    pub(crate) fn in_purge_area(&self, address: usize) -> bool {
        self.ranges.is_some_and(|ranges| contains(ranges, address))
    }

    /// Whether `term`'s object lies in any literal area, including the purge area.
    // Port of erts/emulator/beam/global.h:1568 (`erts_is_literal`), OTP-29.1.1.
    pub fn is_literal(&self, address: u64) -> bool {
        is_literal_address(address as usize)
    }
}

/// Publish the literal purge view selected by the collector.
// Port of erts/emulator/beam/beam_bif_load.c (`ERTS_SET_COPY_LITERAL_AREA`), OTP-29.1.1.
pub fn publish_copy_literal_areas(areas: Option<&Arc<[(usize, usize)]>>) {
    crate::raw::publish_copy_literal_areas(areas);
}

/// Read the current literal purge view, or an empty view when no purge is active.
// Port of erts/emulator/beam/global.h (`INITIALIZE_LITERAL_PURGE_AREA`), OTP-29.1.1.
pub fn copy_literal_areas() -> LiteralAreas<'static> {
    LiteralAreas::from_purge_ranges(crate::raw::copy_literal_areas())
}

/// Clear the collector's view if it still points at `areas`.
pub fn clear_copy_literal_areas(areas: &Arc<[(usize, usize)]>) {
    crate::raw::clear_copy_literal_areas(areas);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::HeapAlloc;

    #[test]
    fn literal_chunks_share_the_reserved_range_and_keep_purge_tracking() {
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

        let literals = LiteralAreas::from_purge_ranges(&ranges);
        assert!(!literals.keeps(first as u64));
        assert!(LiteralAreas::empty().keeps(first as u64));

        drop(heap);
        assert!(is_literal_address(first));
        assert!(LiteralAreas::empty().is_literal(first as u64));
    }
}
