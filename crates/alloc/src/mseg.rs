//! Port of erts/emulator/sys/common/erl_mseg.c, OTP-29.1.1.

use crate::instances::thread_alloc_ix;
use crate::mmap::default_mapper;
use crate::raw::{
    ERTS_MMAP_SUPERALIGNED_BITS, ERTS_MMAP_SUPERALIGNED_SIZE, MapError, RawRegion, page_size,
};
use arinsal_erts_process::aux_work_tmo::{
    ERTS_SSI_AUX_WORK_MSEG_CACHE_CHECK, erts_set_aux_work_timeout,
};

pub(crate) use crate::raw::mseg::erts_mseg_init;
use crate::raw::mseg::with_mseg_allocator;

const CACHE_AREAS: usize = 32 - ERTS_MMAP_SUPERALIGNED_BITS as usize;
const MAX_CACHE_SIZE: usize = 30;
const UNPOWERED: usize = CACHE_AREAS;
const FREE: usize = UNPOWERED + 1;

/// Port of `erts_mseg_alloc_opt` and `erts_mseg_dealloc_opt` (erl_mseg.c).
pub(crate) fn with_mseg_opt<R>(opts: MsegOptions, f: impl FnOnce(&mut MsegAllocator) -> R) -> R {
    let ix = if opts.scheduler_specific {
        thread_alloc_ix()
    } else {
        0
    };
    with_mseg_allocator(ix, f)
}

/// `erts_mseg_alloc_opt` (erl_mseg.h): a segment of at least `size` bytes from the instance
/// `opts` selects.
// Port of erl_mseg.c (erts_mseg_alloc_opt), OTP-29.1.1.
pub fn erts_mseg_alloc_opt(
    size: usize,
    flags: SegmentFlags,
    opts: MsegOptions,
) -> Result<Segment, MapError> {
    with_mseg_opt(opts, |ma| ma.alloc(size, flags))
}

/// `erts_mseg_no` (erl_mseg.h): the segments currently allocated by the instance `opts`
/// selects.
// Port of erl_mseg.c (erts_mseg_no), OTP-29.1.1.
pub(crate) fn erts_mseg_no(opts: MsegOptions) -> usize {
    with_mseg_opt(opts, |ma| ma.status.segments_current)
}

/// `erts_mseg_dealloc_opt` (erl_mseg.h): cache or unmap a segment of the instance `opts` selects.
// Port of erl_mseg.c (erts_mseg_dealloc_opt), OTP-29.1.1.
pub fn erts_mseg_dealloc_opt(segment: Segment, opts: MsegOptions) {
    with_mseg_opt(opts, |ma| ma.dealloc(segment, opts));
}

/// `erts_mseg_clear_cache` (erl_mseg.h): destroy the cached segments of the calling thread's
/// instance and of instance 0.
// Port of erl_mseg.c:681 (erts_mseg_clear_cache), OTP-29.1.1.
pub fn erts_mseg_clear_cache() {
    with_mseg_allocator(thread_alloc_ix(), MsegAllocator::clear_cache);
    with_mseg_allocator(0, MsegAllocator::clear_cache);
}

/// `*size_p` of an `erts_mseg_test` op (`UWord *`).
fn size_word(size_p: usize) -> crate::raw::WordView {
    crate::raw::WordView::new(size_p as *mut u64, 1)
}

/// The mapping `erts_mseg_test` op `0x401`/`0x403` handed out, back as its segment.
fn test_segment(seg: usize, size: usize) -> Segment {
    Segment::from_region(
        crate::raw::mmap::carrier_region(seg, size),
        SegmentFlags::PageAligned,
    )
}

/// A segment handed out to an `erts_mseg_test` caller as its address.
fn test_segment_address(segment: Segment) -> usize {
    segment.into_region().into_raw_parts().0
}

/// `erts_mseg_test(op, a1, a2, a3)`: the segment ops of `allocator_test.h` on
/// `erts_mseg_default_opt` (instance 0), `a1`/`a3` being `UWord *` sizes the op updates.
// Port of erts/emulator/sys/common/erl_mseg.c (erts_mseg_test), OTP-29.1.1.
pub fn erts_mseg_test(op: usize, a1: usize, a2: usize, a3: usize) -> usize {
    let opt = MsegOptions::default();
    match op {
        0x400 => 1,
        0x401 => {
            let size = size_word(a1).read_word(0).expect("size_p") as usize;
            match erts_mseg_alloc_opt(size, SegmentFlags::PageAligned, opt) {
                Ok(segment) => {
                    size_word(a1).write_word(0, segment.len() as u64);
                    test_segment_address(segment)
                }
                Err(_) => 0,
            }
        }
        0x402 => {
            erts_mseg_dealloc_opt(test_segment(a1, a2), opt);
            0
        }
        0x403 => {
            let new_size = size_word(a3).read_word(0).expect("new_size_p") as usize;
            let old = (a1 != 0).then(|| test_segment(a1, a2));
            match with_mseg_opt(opt, |ma| {
                ma.realloc(old, new_size, SegmentFlags::PageAligned, opt)
            }) {
                Ok(Some(segment)) => {
                    size_word(a3).write_word(0, segment.len() as u64);
                    test_segment_address(segment)
                }
                Ok(None) | Err(_) => 0,
            }
        }
        0x404 => {
            erts_mseg_clear_cache();
            0
        }
        0x405 => erts_mseg_no(opt),
        // `tot_cache_size(ERTS_MSEG_ALLCTR_IX(0))` under its lock.
        0x406 => with_mseg_allocator(0, |ma| ma.status.cached_segments),
        _ => panic!("erts_mseg_test: op {op:#x} is not supported"),
    }
}

/// Enables cache checks for the allocator of the initializing thread.
// Port of erl_mseg.c (erts_mseg_late_init), OTP-29.1.1.
pub fn erts_mseg_late_init() {
    with_mseg_allocator(thread_alloc_ix(), |ma| {
        ma.is_init_done = true;
        if ma.status.cached_segments != 0 {
            ma.schedule_cache_check();
        }
    });
}

/// Runs one cache check on the calling allocator index.
// Port of erl_mseg.c (erts_mseg_cache_check, mseg_cache_check), OTP-29.1.1.
pub fn erts_mseg_cache_check() {
    with_mseg_allocator(thread_alloc_ix(), |ma| {
        ma.drop_oldest();
        if ma.status.cached_segments == 0 {
            ma.is_cache_check_scheduled = false;
            erts_set_aux_work_timeout(ma.instance, ERTS_SSI_AUX_WORK_MSEG_CACHE_CHECK, false);
        }
        ma.calls.check_cache.inc();
    });
}

/// Returns information for index zero or for the reporting allocator thread's index.
// Port of erl_mseg.c (erts_mseg_info), OTP-29.1.1.
pub fn erts_mseg_info(ix: usize) -> InstanceInfo {
    with_mseg_allocator(ix, |ma| {
        let info = ma.info();
        ma.status.segments_max = ma.status.segments_current;
        ma.status.size_max = ma.status.size_current;
        info
    })
}

/// Superaligned segment unit (`MSEG_ALIGNED_SIZE = 1 << ERTS_MMAP_SUPERALIGNED_BITS`), bounded
/// below by the host page size.
/// Port of erts/emulator/sys/common/erl_mseg.h:46-51, OTP-29.1.1.
#[inline]
pub fn superaligned_size() -> usize {
    ERTS_MMAP_SUPERALIGNED_SIZE.max(page_size())
}

/// Cache and realloc policy from `erts_mseg_default_opt`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct MsegOptions {
    /// Keep deallocated segments in the cache.
    pub cache: bool,
    /// Preserve contents when a segment must be recreated.
    pub preserve: bool,
    /// Minimum shrink threshold in bytes.
    pub absolute_shrink_threshold: usize,
    /// Minimum shrink ratio in percent.
    pub relative_shrink_threshold: usize,
    /// Select the scheduler instance.
    pub scheduler_specific: bool,
}

impl Default for MsegOptions {
    fn default() -> Self {
        Self {
            cache: true,
            preserve: true,
            absolute_shrink_threshold: 0,
            relative_shrink_threshold: 0,
            scheduler_specific: false,
        }
    }
}

/// `ErtsMsegInit_t`: the cache limits (`amcbf`, `rmcbf`, `mcs`) and the start options of the
/// default and literal mappers.
// Port of erts/emulator/sys/common/erl_mseg.h (ErtsMsegInit_t,
// ERTS_MSEG_INIT_DEFAULT_INITIALIZER), OTP-29.1.1.
#[derive(Clone, Copy, Debug)]
pub(crate) struct ErtsMsegInit {
    pub(crate) cache: CacheConfig,
    pub(crate) dflt_mmap: crate::mmap::MmapInit,
    pub(crate) literal_mmap: crate::mmap::MmapInit,
}

impl Default for ErtsMsegInit {
    fn default() -> Self {
        Self {
            cache: CacheConfig::default(),
            dflt_mmap: crate::mmap::DEFAULT_INIT,
            literal_mmap: crate::mmap::LITERAL_INIT,
        }
    }
}

/// Cache limits configured from `ErtsMsegInit_t`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CacheConfig {
    pub absolute_bad_fit: usize,
    pub relative_bad_fit: usize,
    pub max_cache_size: usize,
}

impl Default for CacheConfig {
    fn default() -> Self {
        Self {
            absolute_bad_fit: 4 * 1024 * 1024,
            relative_bad_fit: 20,
            max_cache_size: 10,
        }
    }
}

/// Segment allocation mode; powered segments require superalignment.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SegmentFlags {
    PageAligned,
    PowerOfTwo,
}

/// A mapped segment with its original allocation mode.
pub struct Segment {
    region: std::mem::ManuallyDrop<RawRegion>,
    flags: SegmentFlags,
}

impl Segment {
    /// The segment made of `region`, mapped with `flags` (`ERTS_MSEG_FLG_2POW` or none).
    pub(crate) fn from_region(region: RawRegion, flags: SegmentFlags) -> Self {
        Self {
            region: std::mem::ManuallyDrop::new(region),
            flags,
        }
    }

    /// The mapping of the segment.
    pub(crate) fn into_region(self) -> RawRegion {
        let (address, size) = (self.as_ptr() as usize, self.len());
        std::mem::forget(self);
        crate::raw::mmap::carrier_region(address, size)
    }

    /// Segment base address.
    pub fn as_ptr(&self) -> *mut u8 {
        self.region.as_ptr()
    }
    /// Segment size.
    pub fn len(&self) -> usize {
        self.region.len()
    }
    /// Whether the segment has zero bytes.
    pub fn is_empty(&self) -> bool {
        self.region.is_empty()
    }

    /// The whole segment as bytes, or `None` when it is not readable.
    pub fn bytes(&self) -> Option<&[u8]> {
        self.region.bytes()
    }

    /// The whole segment as mutable bytes, or `None` when it is not writable.
    pub fn bytes_mut(&mut self) -> Option<&mut [u8]> {
        self.region.bytes_mut()
    }

    /// Reads a checked byte from the segment.
    pub fn read_byte(&self, offset: usize) -> Option<u8> {
        self.region.read_byte(offset)
    }

    /// Writes a checked byte to the segment.
    pub fn write_byte(&mut self, offset: usize, value: u8) -> bool {
        self.region.write_byte(offset, value)
    }

    /// Reads a checked native word from the segment.
    #[inline]
    pub fn read_word(&self, offset: usize) -> Option<usize> {
        self.region.read_word(offset)
    }

    /// Writes a checked native word to the segment.
    #[inline]
    pub fn write_word(&mut self, offset: usize, value: usize) -> bool {
        self.region.write_word(offset, value)
    }

    /// Advises the OS about a page-aligned range inside this segment.
    pub fn advise_range(&mut self, offset: usize, len: usize, advice: i32) -> Result<(), MapError> {
        self.region.advise_range(offset, len, advice)
    }

    /// Resizes this segment while keeping the original alive if mapping fails.
    pub fn resize_preserving(
        &mut self,
        new_size: usize,
        flags: SegmentFlags,
    ) -> Result<(), MapError> {
        let wanted = rounded_size(new_size, flags);
        default_mapper().resize(&mut self.region, wanted, flags == SegmentFlags::PowerOfTwo)?;
        self.flags = flags;
        Ok(())
    }
}

impl Drop for Segment {
    fn drop(&mut self) {
        let region = crate::raw::mmap::carrier_region(self.as_ptr() as usize, self.len());
        default_mapper().unmap(region);
    }
}

/// `CallCounter`: the `{giga_no, no}` pair of 32-bit counters of a mseg call.
// Port of erts/emulator/sys/common/erl_mseg.c (CallCounter), OTP-29.1.1.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct CallCount {
    /// `giga_no`.
    pub giga: u32,
    /// `no`, below `ONE_GIGA`.
    pub count: u32,
}

/// `ONE_GIGA` (erl_mseg.c).
const ONE_GIGA: u32 = 1_000_000_000;

impl CallCount {
    // Port of erts/emulator/sys/common/erl_mseg.c (INC_CC), OTP-29.1.1.
    pub(crate) fn inc(&mut self) {
        if self.count == ONE_GIGA - 1 {
            self.giga = self.giga.wrapping_add(1);
            self.count = 0;
        } else {
            self.count += 1;
        }
    }

    // Port of erts/emulator/sys/common/erl_mseg.c (DEC_CC), OTP-29.1.1.
    fn dec(&mut self) {
        if self.count == 0 {
            self.giga = self.giga.wrapping_sub(1);
            self.count = ONE_GIGA - 1;
        } else {
            self.count -= 1;
        }
    }
}

/// All nine counters printed by mseg allocator info.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct MsegCalls {
    pub alloc: CallCount,
    pub dealloc: CallCount,
    pub realloc: CallCount,
    pub create: CallCount,
    pub create_resize: CallCount,
    pub destroy: CallCount,
    pub recreate: CallCount,
    pub clear_cache: CallCount,
    pub check_cache: CallCount,
}

/// Segment status tuple fields reported by `system_info({allocator, mseg_alloc})`.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct SegmentStatus {
    pub cached_segments: usize,
    pub cache_hits: u64,
    pub segments_current: usize,
    pub segments_max: usize,
    pub segments_max_ever: usize,
    pub segments_watermark: usize,
    pub size_current: usize,
    pub size_max: usize,
    pub size_max_ever: usize,
}

/// Rust representation of one `{instance, Ix, [...]}` info entry.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct InstanceInfo {
    pub instance: usize,
    pub version: &'static str,
    pub config: CacheConfig,
    pub status: SegmentStatus,
    pub calls: MsegCalls,
}

#[derive(Default)]
struct CacheNode {
    segment: Option<Segment>,
    next: Option<usize>,
    prev: Option<usize>,
}

#[derive(Clone, Copy, Default)]
struct CacheQueue {
    head: Option<usize>,
    tail: Option<usize>,
}

/// A scheduler-local segment allocator and cache.
pub struct MsegAllocator {
    pub instance: usize,
    pub config: CacheConfig,
    status: SegmentStatus,
    calls: MsegCalls,
    is_init_done: bool,
    is_cache_check_scheduled: bool,
    cache: [CacheNode; MAX_CACHE_SIZE],
    queues: [CacheQueue; FREE + 1],
}

impl MsegAllocator {
    /// Creates one allocator instance. Instance zero is the global instance.
    pub fn new(instance: usize, mut config: CacheConfig) -> Self {
        config.max_cache_size = config.max_cache_size.min(MAX_CACHE_SIZE);
        let mut allocator = Self {
            instance,
            config,
            status: SegmentStatus::default(),
            calls: MsegCalls::default(),
            is_init_done: false,
            is_cache_check_scheduled: false,
            cache: std::array::from_fn(|_| CacheNode::default()),
            queues: [CacheQueue::default(); FREE + 1],
        };
        for node in 0..config.max_cache_size {
            allocator.push_head(FREE, node);
        }
        allocator
    }

    /// Maps a segment, reusing a compatible cached mapping when possible.
    /// Port of erts/emulator/sys/common/erl_mseg.c:687 (mseg_alloc), OTP-29.1.1.
    pub fn alloc(&mut self, requested: usize, flags: SegmentFlags) -> Result<Segment, MapError> {
        self.calls.alloc.inc();
        let size = rounded_size(requested, flags);
        if self.status.cached_segments != 0
            && let Some(segment) = self.cache_get_segment(size, flags)
        {
            self.account_alloc(segment.len());
            return Ok(segment);
        }
        self.calls.create.inc();
        let region = default_mapper().map(size, flags == SegmentFlags::PowerOfTwo, false)?;
        let segment = Segment::from_region(region, flags);
        self.account_alloc(segment.len());
        Ok(segment)
    }

    /// Returns a segment to the cache or unmaps it according to mcs.
    /// Port of erts/emulator/sys/common/erl_mseg.c (mseg_dealloc), OTP-29.1.1.
    pub fn dealloc(&mut self, segment: Segment, options: MsegOptions) {
        self.status.segments_current -= 1;
        self.status.size_current -= segment.len();
        if options.cache && self.cache_segment(segment) {
            self.schedule_cache_check();
        } else {
            self.calls.destroy.inc();
        }
        self.calls.dealloc.inc();
    }

    /// Resizes a segment while preserving the original prefix.
    /// Port of erts/emulator/sys/common/erl_mseg.c:757 (mseg_realloc), OTP-29.1.1.
    pub fn realloc(
        &mut self,
        segment: Option<Segment>,
        new_size: usize,
        flags: SegmentFlags,
        options: MsegOptions,
    ) -> Result<Option<Segment>, MapError> {
        let Some(segment) = segment else {
            let segment = self.alloc(new_size, flags)?;
            self.calls.alloc.dec();
            return Ok(Some(segment));
        };
        if new_size == 0 {
            self.dealloc(segment, options);
            self.calls.dealloc.dec();
            return Ok(None);
        }
        let old_size = segment.len();
        let wanted = rounded_size(new_size, flags);
        if wanted > old_size && !options.preserve {
            self.dealloc(segment, options);
            self.calls.dealloc.dec();
            let replacement = self.alloc(new_size, flags)?;
            self.calls.alloc.dec();
            self.calls.realloc.inc();
            return Ok(Some(replacement));
        }
        if wanted < old_size {
            let shrink = old_size - wanted;
            if shrink < options.absolute_shrink_threshold
                && (shrink as u128) * 100
                    < (options.relative_shrink_threshold as u128) * old_size as u128
            {
                self.calls.realloc.inc();
                return Ok(Some(segment));
            }
        }
        let mut segment = segment;
        if wanted != old_size {
            self.calls.recreate.inc();
            segment.resize_preserving(wanted, flags)?;
        }
        let result_size = segment.len();
        self.calls.realloc.inc();
        self.status.size_current = self.status.size_current - old_size + result_size;
        self.status.size_max = self.status.size_max.max(self.status.size_current);
        self.status.size_max_ever = self.status.size_max_ever.max(self.status.size_current);
        Ok(Some(segment))
    }

    /// Resizes an owned segment without consuming it on mapping failure.
    pub fn resize_carrier(
        &mut self,
        segment: &mut Segment,
        new_size: usize,
        flags: SegmentFlags,
        options: MsegOptions,
    ) -> Result<(), MapError> {
        let old_size = segment.len();
        let wanted = rounded_size(new_size, flags);
        if wanted < old_size {
            let shrink = old_size - wanted;
            if shrink < options.absolute_shrink_threshold
                && (shrink as u128) * 100
                    < (options.relative_shrink_threshold as u128) * old_size as u128
            {
                self.calls.realloc.inc();
                return Ok(());
            }
        }
        if wanted != old_size {
            self.calls.recreate.inc();
            if let Err(error) = segment.resize_preserving(wanted, flags) {
                self.calls.realloc.inc();
                return Err(error);
            }
            let new_size = segment.len();
            self.status.size_current = self.status.size_current - old_size + new_size;
            self.status.size_max = self.status.size_max.max(self.status.size_current);
            self.status.size_max_ever = self.status.size_max_ever.max(self.status.size_current);
        }
        self.calls.realloc.inc();
        Ok(())
    }

    /// Destroys all cached mappings.
    /// Port of erts/emulator/sys/common/erl_mseg.c:681 (erts_mseg_clear_cache), OTP-29.1.1.
    pub fn clear_cache(&mut self) {
        self.calls.clear_cache.inc();
        for queue in 0..=UNPOWERED {
            while let Some(node) = self.queues[queue].tail {
                self.drop_cache_node(queue, node);
            }
        }
    }

    /// Drops one cached segment, as scheduler aux-work does.
    /// Port of erts/emulator/sys/common/erl_mseg.c (mseg_check_cache), OTP-29.1.1.
    pub fn check_cache(&mut self) -> bool {
        let dropped = self.drop_oldest();
        self.calls.check_cache.inc();
        dropped
    }

    fn drop_oldest(&mut self) -> bool {
        let oldest =
            (0..=UNPOWERED).find_map(|queue| self.queues[queue].tail.map(|node| (queue, node)));
        if let Some((queue, node)) = oldest {
            self.drop_cache_node(queue, node);
        }
        oldest.is_some()
    }

    /// Returns the data fields in OTP's version 0.9 info shape.
    pub fn info(&self) -> InstanceInfo {
        InstanceInfo {
            instance: self.instance,
            version: "0.9",
            config: self.config,
            status: self.status,
            calls: self.calls,
        }
    }

    fn account_alloc(&mut self, size: usize) {
        self.status.segments_current += 1;
        self.status.segments_max = self.status.segments_max.max(self.status.segments_current);
        self.status.segments_max_ever = self
            .status
            .segments_max_ever
            .max(self.status.segments_current);
        self.status.segments_watermark = self
            .status
            .segments_watermark
            .max(self.status.segments_current);
        self.status.size_current += size;
        self.status.size_max = self.status.size_max.max(self.status.size_current);
        self.status.size_max_ever = self.status.size_max_ever.max(self.status.size_current);
    }

    // Port of erl_mseg.c (schedule_cache_check), OTP-29.1.1.
    fn schedule_cache_check(&mut self) {
        if !self.is_cache_check_scheduled && self.is_init_done {
            erts_set_aux_work_timeout(self.instance, ERTS_SSI_AUX_WORK_MSEG_CACHE_CHECK, true);
            self.is_cache_check_scheduled = true;
        }
    }

    // Port of erl_mseg.c (cache_bless_segment), OTP-29.1.1.
    fn cache_segment(&mut self, segment: Segment) -> bool {
        let queue = match segment.flags {
            SegmentFlags::PowerOfTwo => {
                let Some(queue) = powered_class(segment.len()) else {
                    return false;
                };
                queue
            }
            SegmentFlags::PageAligned => UNPOWERED,
        };
        let node = if let Some(node) = self.queues[FREE].head {
            self.unlink(FREE, node);
            self.status.cached_segments += 1;
            node
        } else if queue == UNPOWERED {
            let victim = self.queues[UNPOWERED]
                .tail
                .map(|node| (UNPOWERED, node))
                .or_else(|| {
                    (0..CACHE_AREAS)
                        .find_map(|class| self.queues[class].tail.map(|node| (class, node)))
                });
            let Some((class, node)) = victim else {
                return false;
            };
            self.unlink(class, node);
            drop(self.cache[node].segment.take());
            self.calls.destroy.inc();
            node
        } else {
            return false;
        };
        self.cache[node].segment = Some(segment);
        self.push_head(queue, node);
        true
    }

    // Port of erl_mseg.c (cache_get_segment), OTP-29.1.1.
    fn cache_get_segment(&mut self, size: usize, flags: SegmentFlags) -> Option<Segment> {
        if flags == SegmentFlags::PowerOfTwo {
            let class = powered_class(size)?;
            let (queue, node) = (class..CACHE_AREAS)
                .find_map(|queue| self.queues[queue].head.map(|node| (queue, node)))?;
            let segment = self.take_cache_node(queue, node);
            self.status.cache_hits += 1;
            if segment.len() == size {
                return Some(segment);
            }
            let (region, tail) = segment
                .into_region()
                .split_at(size)
                .expect("powered segment split");
            default_mapper().unmap(tail);
            self.calls.destroy.inc();
            return Some(Segment::from_region(region, flags));
        }
        let mut best = None;
        let mut best_diff = usize::MAX;
        let mut next = self.queues[UNPOWERED].head;
        while let Some(node) = next {
            let entry = &self.cache[node];
            next = entry.next;
            let current = entry.segment.as_ref().expect("cached segment").len();
            if let Some(diff) = current.checked_sub(size) {
                if diff < self.config.absolute_bad_fit
                    && (diff as u128) * 100 < self.config.relative_bad_fit as u128 * size as u128
                {
                    self.status.cache_hits += 1;
                    return Some(self.take_cache_node(UNPOWERED, node));
                }
                if diff < best_diff {
                    best = Some(node);
                    best_diff = diff;
                }
            }
        }
        let entry = &mut self.cache[best?];
        let segment = entry.segment.take().expect("cached segment");
        let (region, tail) = segment
            .into_region()
            .split_at(size)
            .expect("page-aligned segment split");
        entry.segment = Some(Segment::from_region(tail, flags));
        self.status.cache_hits += 1;
        Some(Segment::from_region(region, flags))
    }

    fn push_head(&mut self, queue: usize, node: usize) {
        let queue = &mut self.queues[queue];
        self.cache[node].next = queue.head;
        self.cache[node].prev = None;
        if let Some(head) = queue.head {
            self.cache[head].prev = Some(node);
        } else {
            queue.tail = Some(node);
        }
        queue.head = Some(node);
    }

    fn unlink(&mut self, queue: usize, node: usize) {
        let queue = &mut self.queues[queue];
        let prev = self.cache[node].prev.take();
        let next = self.cache[node].next.take();
        if let Some(prev) = prev {
            self.cache[prev].next = next;
        } else {
            queue.head = next;
        }
        if let Some(next) = next {
            self.cache[next].prev = prev;
        } else {
            queue.tail = prev;
        }
    }

    fn take_cache_node(&mut self, queue: usize, node: usize) -> Segment {
        self.unlink(queue, node);
        let segment = self.cache[node].segment.take().expect("cached segment");
        self.push_head(FREE, node);
        self.status.cached_segments -= 1;
        segment
    }

    fn drop_cache_node(&mut self, queue: usize, node: usize) {
        drop(self.take_cache_node(queue, node));
        self.calls.destroy.inc();
        self.status.segments_watermark = self.status.segments_watermark.wrapping_sub(1);
    }
}

fn powered_class(size: usize) -> Option<usize> {
    let class = size.ilog2().checked_sub(ERTS_MMAP_SUPERALIGNED_BITS)? as usize;
    (class < CACHE_AREAS).then_some(class)
}

/// Builds a global instance and one independent instance per scheduler.
pub fn instances(schedulers: usize, config: CacheConfig) -> Vec<MsegAllocator> {
    (0..=schedulers)
        .map(|ix| MsegAllocator::new(ix, config))
        .collect()
}

fn rounded_size(size: usize, flags: SegmentFlags) -> usize {
    let page = page_size();
    let alignment = if flags == SegmentFlags::PowerOfTwo {
        superaligned_size()
    } else {
        page
    };
    let aligned = size.max(1).saturating_add(alignment - 1) & !(alignment - 1);
    if flags == SegmentFlags::PowerOfTwo {
        aligned.checked_next_power_of_two().unwrap_or(aligned)
    } else {
        aligned
    }
}
