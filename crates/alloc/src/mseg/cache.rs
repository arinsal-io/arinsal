//! The cache of an `ErtsMsegAllctr_t`: free ranges of address space that merge with their
//! neighbours.
//!
//! A garbage collection takes a segment for the largest heap the process may need, and cuts it to
//! the size that was needed. The part cut off and the rest, which is freed later, become one range
//! again here, so the next collection finds a whole segment.
// Beyond erts, whose cache keeps the freed segments as they are and unmaps what is cut off
// (docs/runtime/segment-cache.md).

use super::MAX_CACHE_SIZE;
use crate::mmap::{ERTS_DFLT_MMAPPER, erts_mmap_same_area};

/// A range of whole pages, mapped and unused.
#[derive(Clone, Copy, Default, Debug, Eq, PartialEq)]
pub(super) struct FreeRange {
    pub(super) seg: usize,
    pub(super) size: usize,
}

impl FreeRange {
    fn end(self) -> usize {
        self.seg + self.size
    }
}

/// The free ranges of one kind of segment (`ERTS_MSEG_FLG_2POW` or not) in address order. No two
/// of them could be merged.
#[derive(Clone, Copy)]
pub(super) struct FreeRanges {
    range: [FreeRange; MAX_CACHE_SIZE],
    no: usize,
    /// Bytes in all ranges.
    size: usize,
    /// The least `size` since the last [`Self::begin_period`]: what no request needed.
    unused: usize,
    /// What was not needed in the period before and is still here, to be destroyed step by step.
    due: usize,
}

impl FreeRanges {
    pub(super) const EMPTY: Self = Self {
        range: [FreeRange { seg: 0, size: 0 }; MAX_CACHE_SIZE],
        no: 0,
        size: 0,
        unused: 0,
        due: 0,
    };

    /// Number of ranges.
    pub(super) fn no(&self) -> usize {
        self.no
    }

    fn ranges(&self) -> &[FreeRange] {
        &self.range[..self.no]
    }

    fn remove(&mut self, i: usize) -> FreeRange {
        let range = self.range[i];
        self.range.copy_within(i + 1..self.no, i);
        self.no -= 1;
        range
    }

    /// A request took `size` bytes.
    fn took(&mut self, size: usize) {
        self.size -= size;
        self.unused = self.unused.min(self.size);
        self.due = self.due.min(self.unused);
    }

    /// `size` bytes are to be destroyed, first of all what is not needed.
    fn gave_up(&mut self, size: usize) {
        self.size -= size;
        self.unused = self.unused.saturating_sub(size);
        self.due = self.due.saturating_sub(size);
    }

    /// Index and size of the smallest range that `fits`.
    fn smallest(&self, fits: impl Fn(usize) -> bool) -> Option<(usize, usize)> {
        let sizes = self.ranges().iter().map(|range| range.size).enumerate();
        sizes
            .filter(|&(_, size)| fits(size))
            .min_by_key(|&(_, size)| size)
    }

    /// The size of the smallest range, for the choice of the one to give up.
    pub(super) fn smallest_size(&self) -> Option<usize> {
        self.smallest(|_| true).map(|(_, size)| size)
    }

    /// `size` bytes from the start of the smallest range that has them. The whole range is taken
    /// if `keep_rest` declines the rest.
    pub(super) fn take(
        &mut self,
        size: usize,
        keep_rest: impl Fn(usize) -> bool,
    ) -> Option<FreeRange> {
        let (i, csize) = self.smallest(|csize| csize >= size)?;
        let rest = csize - size;
        if rest == 0 || !keep_rest(rest) {
            self.took(csize);
            return Some(self.remove(i));
        }
        let seg = self.range[i].seg;
        self.range[i] = FreeRange {
            seg: seg + size,
            size: rest,
        };
        self.took(size);
        Some(FreeRange { seg, size })
    }

    /// Index of the first range behind `seg`, and whether `[seg, seg + size)` merges with the
    /// range before it and with the one behind it.
    fn place(&self, seg: usize, size: usize) -> (usize, bool, bool) {
        let i = self.ranges().partition_point(|range| range.seg < seg);
        let merges = |low: FreeRange, high: usize| {
            low.end() == high && erts_mmap_same_area(&ERTS_DFLT_MMAPPER, low.seg, high)
        };
        let prev = i > 0 && merges(self.range[i - 1], seg);
        let next = i < self.no && merges(FreeRange { seg, size }, self.range[i].seg);
        (i, prev, next)
    }

    /// Whether `put` would need no further range.
    pub(super) fn has_neighbour(&self, seg: usize, size: usize) -> bool {
        let (_, prev, next) = self.place(seg, size);
        prev || next
    }

    /// Adds `[seg, seg + size)`, merged with its free neighbours. The caller has made sure that a
    /// range is left, or that there is a neighbour.
    pub(super) fn put(&mut self, seg: usize, size: usize) {
        self.size += size;
        let (i, prev, next) = self.place(seg, size);
        match (prev, next) {
            (true, true) => {
                self.range[i - 1].size += size + self.range[i].size;
                self.remove(i);
            }
            (true, false) => self.range[i - 1].size += size,
            (false, true) => {
                self.range[i].seg = seg;
                self.range[i].size += size;
            }
            (false, false) => {
                self.range.copy_within(i..self.no, i + 1);
                self.range[i] = FreeRange { seg, size };
                self.no += 1;
            }
        }
    }

    /// Takes the `size` bytes that start at `seg`, if they are the start of a range.
    pub(super) fn take_at(&mut self, seg: usize, size: usize) -> bool {
        let Ok(i) = self.ranges().binary_search_by_key(&seg, |range| range.seg) else {
            return false;
        };
        let rest = match self.range[i].size.checked_sub(size) {
            None => return false,
            Some(0) => {
                self.took(size);
                self.remove(i);
                return true;
            }
            Some(rest) => rest,
        };
        self.took(size);
        self.range[i] = FreeRange {
            seg: seg + size,
            size: rest,
        };
        true
    }

    /// Bytes to destroy: no request needed them in the last period, nor in this one so far.
    pub(super) fn due(&self) -> usize {
        self.due
    }

    /// Bytes in all ranges.
    pub(super) fn size(&self) -> usize {
        self.size
    }

    /// Takes the smallest range out, or the last `most` bytes of it if it is larger.
    pub(super) fn give_up(&mut self, most: usize) -> Option<FreeRange> {
        let (i, csize) = self.smallest(|_| true)?;
        if csize <= most {
            self.gave_up(csize);
            return Some(self.remove(i));
        }
        self.gave_up(most);
        self.range[i].size -= most;
        Some(FreeRange {
            seg: self.range[i].end(),
            size: most,
        })
    }

    /// What was not needed is due, and `unused` counts anew.
    pub(super) fn begin_period(&mut self) {
        self.due = self.unused;
        self.unused = self.size;
    }
}
