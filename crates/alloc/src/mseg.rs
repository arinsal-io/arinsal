//! Port of erts/emulator/sys/common/erl_mseg.c and erl_mseg.h, OTP-29.1.1.

use crate::instances::thread_alloc_ix;
use crate::mmap::{
    ERTS_DFLT_MMAPPER, ERTS_MMAPFLG_SUPERALIGNED, erts_mmap, erts_mremap, erts_munmap,
};
use crate::raw::mseg::{aligned_mseg_allctr_init, erts_mseg_allctr_ix, with_mseg_allctr};
use crate::raw::{ERTS_MMAP_SUPERALIGNED_BITS, page_size};
use arinsal_erts_process::aux_work_tmo::{
    ERTS_SSI_AUX_WORK_MSEG_CACHE_CHECK, erts_set_aux_work_timeout,
};

/// `ERTS_MSEG_FLG_NONE` (erl_mseg.h).
pub const ERTS_MSEG_FLG_NONE: u32 = 0;
/// `ERTS_MSEG_FLG_2POW` (erl_mseg.h): a superaligned power-of-two segment.
pub const ERTS_MSEG_FLG_2POW: u32 = 1 << 0;

/// `MSEG_ALIGN_BITS` (erl_mseg.h).
const MSEG_ALIGN_BITS: u32 = ERTS_MMAP_SUPERALIGNED_BITS;
/// `MSEG_ALIGNED_SIZE` (erl_mseg.h).
pub const MSEG_ALIGNED_SIZE: usize = 1 << MSEG_ALIGN_BITS;

const CACHE_AREAS: usize = 32 - MSEG_ALIGN_BITS as usize;
const MAX_CACHE_SIZE: usize = 30;

/// `ALIGNED_CEILING(X)` (erl_mseg.c).
const fn aligned_ceiling(x: usize) -> usize {
    (x + (MSEG_ALIGNED_SIZE - 1)) & !(MSEG_ALIGNED_SIZE - 1)
}

/// `ERTS_PAGEALIGNED_CEILING(X)` (sys.h).
fn pagealigned_ceiling(x: usize) -> usize {
    let page = page_size();
    (x + (page - 1)) & !(page - 1)
}

/// `IS_2POW(X)` (erl_mseg.c).
const fn is_2pow(x: usize) -> bool {
    x != 0 && x & (x - 1) == 0
}

/// `ceil_2pow(x)` (erl_mseg.c).
const fn ceil_2pow(x: usize) -> usize {
    let mut x = x - 1;
    let mut i = 32;
    while i != 0 {
        x |= x >> i;
        i >>= 1;
    }
    x + 1
}

/// `SIZE_TO_CACHE_AREA_IDX(S)` (erl_mseg.c): `LSB(S) - MSEG_ALIGN_BITS` for a power of two.
fn size_to_cache_area_idx(size: usize) -> isize {
    // `LSB` is the de Bruijn lookup of the lowest set bit of the low 32 bits.
    let low = size as u32;
    let lsb = if low == 0 { 0 } else { low.trailing_zeros() };
    lsb as isize - MSEG_ALIGN_BITS as isize
}

/// `MSEG_FLG_IS_2POW(X)` (erl_mseg.c).
const fn mseg_flg_is_2pow(flags: u32) -> bool {
    flags & ERTS_MSEG_FLG_2POW != 0
}

/// `ErtsMsegOpt_t` (erl_mseg.h).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ErtsMsegOpt {
    /// `cache`: keep deallocated segments in the cache.
    pub cache: bool,
    /// `preserv`: keep the contents when a segment is recreated.
    pub preserv: bool,
    /// `abs_shrink_th`.
    pub abs_shrink_th: usize,
    /// `rel_shrink_th`.
    pub rel_shrink_th: usize,
    /// `sched_spec`: the instance of the calling thread instead of instance 0.
    pub sched_spec: bool,
}

/// `erts_mseg_default_opt` (erl_mseg.c).
pub const ERTS_MSEG_DEFAULT_OPT: ErtsMsegOpt = ErtsMsegOpt {
    cache: true,
    preserv: true,
    abs_shrink_th: 0,
    rel_shrink_th: 0,
    sched_spec: false,
};

impl Default for ErtsMsegOpt {
    fn default() -> Self {
        ERTS_MSEG_DEFAULT_OPT
    }
}

/// `ErtsMsegInit_t`: the cache limits (`amcbf`, `rmcbf`, `mcs`), the instance counts and the
/// start options of the default and literal mappers.
// Port of erts/emulator/sys/common/erl_mseg.h (ErtsMsegInit_t,
// ERTS_MSEG_INIT_DEFAULT_INITIALIZER), OTP-29.1.1.
#[derive(Clone, Copy, Debug)]
pub(crate) struct ErtsMsegInit {
    pub(crate) cache: CacheConfig,
    /// `nos`: scheduler instances.
    pub(crate) nos: usize,
    /// `ndai`: dirty alloc instances.
    pub(crate) ndai: usize,
    pub(crate) dflt_mmap: crate::mmap::ErtsMMapInit,
    pub(crate) literal_mmap: crate::mmap::ErtsMMapInit,
}

impl Default for ErtsMsegInit {
    fn default() -> Self {
        Self {
            cache: CacheConfig::default(),
            nos: 0,
            ndai: 0,
            dflt_mmap: crate::mmap::ERTS_MMAP_INIT_DEFAULT_INITER,
            literal_mmap: crate::mmap::ERTS_MMAP_INIT_LITERAL_INITER,
        }
    }
}

/// `amcbf`, `rmcbf` and `mcs` of `ErtsMsegInit_t` (`abs_max_cache_bad_fit`,
/// `rel_max_cache_bad_fit`, `max_cache_size` of an instance).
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
    fn inc(&mut self) {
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

/// `ErtsMsegCalls` (erl_mseg.c).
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

/// The `status` values `info_status` reports.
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

/// What `erts_mseg_info` reports of one instance: version, options, status and calls.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct InstanceInfo {
    pub instance: usize,
    pub version: &'static str,
    pub config: CacheConfig,
    pub status: SegmentStatus,
    pub calls: MsegCalls,
}

/// `cache_t` (erl_mseg.c): a node of a circular queue, its links being indexes into
/// [`ErtsMsegAllctrState::cache`].
#[derive(Clone, Copy)]
struct CacheT {
    size: usize,
    seg: usize,
    next: u8,
    prev: u8,
}

/// Index of `cache_unpowered_node` in [`ErtsMsegAllctrState::cache`].
const CACHE_UNPOWERED_NODE: usize = MAX_CACHE_SIZE;
/// Index of `cache_powered_node[i]`.
const fn cache_powered_node(i: usize) -> usize {
    MAX_CACHE_SIZE + 1 + i
}
/// Index of `cache_free`.
const CACHE_FREE: usize = MAX_CACHE_SIZE + 1 + CACHE_AREAS;
/// `cache[]`, `cache_unpowered_node`, `cache_powered_node[]` and `cache_free`, in the order of
/// `ErtsMsegAllctr_t`.
const CACHE_NODES: usize = CACHE_FREE + 1;

const _: () = assert!(CACHE_NODES <= u8::MAX as usize);

#[derive(Clone, Copy, Default)]
struct SegmentsCurrent {
    watermark: usize,
    no: usize,
    sz: usize,
}

#[derive(Clone, Copy, Default)]
struct SegmentsMax {
    no: usize,
    sz: usize,
}

/// `ma->segments`.
#[derive(Clone, Copy, Default)]
struct Segments {
    current: SegmentsCurrent,
    max: SegmentsMax,
    max_ever: SegmentsMax,
}

/// The `ErtsMsegAllctr_t` fields behind `ERTS_MSEG_LOCK` (`is_thread_safe` and `mtx` are in
/// [`crate::raw::mseg::ErtsMsegAllctr`]).
// Port of erts/emulator/sys/common/erl_mseg.c (ErtsMsegAllctr_t), OTP-29.1.1.
pub(crate) struct ErtsMsegAllctrState {
    ix: usize,
    is_init_done: bool,
    is_cache_check_scheduled: bool,
    cache: [CacheT; CACHE_NODES],
    cache_size: isize,
    cache_hits: usize,
    segments: Segments,
    max_cache_size: usize,
    abs_max_cache_bad_fit: usize,
    rel_max_cache_bad_fit: usize,
    calls: MsegCalls,
}

/// `ERTS_MSEG_ALLCTR_SS()`.
fn erts_mseg_allctr_ss() -> &'static crate::raw::mseg::ErtsMsegAllctr {
    erts_mseg_allctr_ix(thread_alloc_ix())
}

/// `ERTS_MSEG_ALLCTR_OPT(OPT)`.
fn erts_mseg_allctr_opt(opt: &ErtsMsegOpt) -> &'static crate::raw::mseg::ErtsMsegAllctr {
    if opt.sched_spec {
        erts_mseg_allctr_ss()
    } else {
        erts_mseg_allctr_ix(0)
    }
}

/// `ERTS_MSEG_LOCK(ma)` + `ERTS_DBG_MA_CHK_THR_ACCESS(ma)`, `f`, `ERTS_MSEG_UNLOCK(ma)`.
fn mseg_locked<R>(
    ma: &'static crate::raw::mseg::ErtsMsegAllctr,
    f: impl FnOnce(&mut ErtsMsegAllctrState) -> R,
) -> R {
    with_mseg_allctr(ma, f)
}

impl ErtsMsegAllctrState {
    // Port of erl_mseg.c (ERTS_MSEG_ALLOC_STAT), OTP-29.1.1.
    fn alloc_stat(&mut self, sz: usize) {
        let s = &mut self.segments;
        s.current.no += 1;
        if s.max.no < s.current.no {
            s.max.no = s.current.no;
        }
        if s.current.watermark < s.current.no {
            s.current.watermark = s.current.no;
        }
        s.current.sz += sz;
        if s.max.sz < s.current.sz {
            s.max.sz = s.current.sz;
        }
    }

    // Port of erl_mseg.c (ERTS_MSEG_DEALLOC_STAT), OTP-29.1.1.
    fn dealloc_stat(&mut self, sz: usize) {
        debug_assert!(self.segments.current.no > 0 && self.segments.current.sz >= sz);
        self.segments.current.no -= 1;
        self.segments.current.sz -= sz;
    }

    // Port of erl_mseg.c (ERTS_MSEG_REALLOC_STAT), OTP-29.1.1.
    fn realloc_stat(&mut self, osz: usize, nsz: usize) {
        debug_assert!(self.segments.current.sz >= osz);
        self.segments.current.sz = self.segments.current.sz - osz + nsz;
    }

    // Port of erl_mseg.c (schedule_cache_check), OTP-29.1.1.
    fn schedule_cache_check(&mut self) {
        if !self.is_cache_check_scheduled && self.is_init_done {
            erts_set_aux_work_timeout(self.ix, ERTS_SSI_AUX_WORK_MSEG_CACHE_CHECK, true);
            self.is_cache_check_scheduled = true;
        }
    }

    // Port of erl_mseg.c (mseg_create), OTP-29.1.1.
    fn mseg_create(&mut self, flags: u32, sizep: &mut usize) -> usize {
        let mut mmap_flags = 0;
        if mseg_flg_is_2pow(flags) {
            mmap_flags |= ERTS_MMAPFLG_SUPERALIGNED;
        }
        let seg = erts_mmap(&ERTS_DFLT_MMAPPER, mmap_flags, sizep);
        self.calls.create.inc();
        seg
    }

    // Port of erl_mseg.c (mseg_destroy), OTP-29.1.1.
    fn mseg_destroy(&mut self, flags: u32, seg: usize, size: usize) {
        let mut mmap_flags = 0;
        if mseg_flg_is_2pow(flags) {
            mmap_flags |= ERTS_MMAPFLG_SUPERALIGNED;
        }
        erts_munmap(&ERTS_DFLT_MMAPPER, mmap_flags, seg, size);
        self.calls.destroy.inc();
    }

    // Port of erl_mseg.c (mseg_recreate), OTP-29.1.1.
    fn mseg_recreate(
        &mut self,
        flags: u32,
        old_seg: usize,
        old_size: usize,
        sizep: &mut usize,
    ) -> usize {
        let mut mmap_flags = 0;
        if mseg_flg_is_2pow(flags) {
            mmap_flags |= ERTS_MMAPFLG_SUPERALIGNED;
        }
        let new_seg = erts_mremap(&ERTS_DFLT_MMAPPER, mmap_flags, old_seg, old_size, sizep);
        self.calls.recreate.inc();
        new_seg
    }

    // Port of erl_util_queue.h (erts_circleq_*) on the index links of `cache`.
    fn circleq_is_empty(&self, q: usize) -> bool {
        self.cache[q].next as usize == q
    }
    fn circleq_head(&self, q: usize) -> usize {
        self.cache[q].next as usize
    }
    fn circleq_tail(&self, q: usize) -> usize {
        self.cache[q].prev as usize
    }
    fn circleq_remove(&mut self, n: usize) {
        let CacheT { next, prev, .. } = self.cache[n];
        self.cache[next as usize].prev = prev;
        self.cache[prev as usize].next = next;
        self.cache[n].next = n as u8;
        self.cache[n].prev = n as u8;
    }
    fn circleq_push_head(&mut self, q: usize, n: usize) {
        let head = self.cache[q].next;
        self.cache[n].next = head;
        self.cache[n].prev = q as u8;
        self.cache[head as usize].prev = n as u8;
        self.cache[q].next = n as u8;
    }

    // Port of erl_mseg.c (mseg_cache_clear_node), OTP-29.1.1.
    fn mseg_cache_clear_node(&mut self, c: usize) {
        self.cache[c] = CacheT {
            size: 0,
            seg: 0,
            next: c as u8,
            prev: c as u8,
        };
    }

    // Port of erl_mseg.c (cache_bless_segment), OTP-29.1.1.
    fn cache_bless_segment(&mut self, seg: usize, size: usize, flags: u32) -> bool {
        debug_assert!(
            !mseg_flg_is_2pow(flags) || (seg.is_multiple_of(MSEG_ALIGNED_SIZE) && is_2pow(size))
        );
        if !self.circleq_is_empty(CACHE_FREE) {
            // We have free slots, use one to cache the segment.
            let c = self.circleq_head(CACHE_FREE);
            self.circleq_remove(c);
            self.cache[c].seg = seg;
            self.cache[c].size = size;
            if mseg_flg_is_2pow(flags) {
                let ix = size_to_cache_area_idx(size);
                if ix < 0 {
                    return false;
                }
                let ix = ix as usize;
                debug_assert!(ix < CACHE_AREAS);
                self.circleq_push_head(cache_powered_node(ix), c);
            } else {
                self.circleq_push_head(CACHE_UNPOWERED_NODE, c);
            }
            self.cache_size += 1;
            return true;
        } else if !mseg_flg_is_2pow(flags) && !self.circleq_is_empty(CACHE_UNPOWERED_NODE) {
            // Evict the oldest unpowered slot to cache an unpowered (sbc) segment.
            let c = self.circleq_tail(CACHE_UNPOWERED_NODE);
            self.circleq_remove(c);
            let (cseg, csize) = (self.cache[c].seg, self.cache[c].size);
            self.mseg_destroy(ERTS_MSEG_FLG_NONE, cseg, csize);
            self.mseg_cache_clear_node(c);
            self.cache[c].seg = seg;
            self.cache[c].size = size;
            self.circleq_push_head(CACHE_UNPOWERED_NODE, c);
            return true;
        } else if !mseg_flg_is_2pow(flags) {
            // Evict the smallest powered slot to cache an unpowered (sbc) segment.
            for i in 0..CACHE_AREAS {
                if self.circleq_is_empty(cache_powered_node(i)) {
                    continue;
                }
                let c = self.circleq_tail(cache_powered_node(i));
                self.circleq_remove(c);
                let (cseg, csize) = (self.cache[c].seg, self.cache[c].size);
                self.mseg_destroy(ERTS_MSEG_FLG_2POW, cseg, csize);
                self.mseg_cache_clear_node(c);
                self.cache[c].seg = seg;
                self.cache[c].size = size;
                self.circleq_push_head(CACHE_UNPOWERED_NODE, c);
                return true;
            }
        }
        false
    }

    // Port of erl_mseg.c (cache_get_segment), OTP-29.1.1.
    fn cache_get_segment(&mut self, size_p: &mut usize, flags: u32) -> usize {
        let size = *size_p;
        if mseg_flg_is_2pow(flags) {
            debug_assert!(is_2pow(size));
            let ix = size_to_cache_area_idx(size);
            if ix < 0 {
                return 0;
            }
            for i in ix as usize..CACHE_AREAS {
                if self.circleq_is_empty(cache_powered_node(i)) {
                    continue;
                }
                let c = self.circleq_head(cache_powered_node(i));
                self.circleq_remove(c);
                let (csize, seg) = (self.cache[c].size, self.cache[c].seg);
                self.cache_size -= 1;
                self.cache_hits += 1;
                // Link to the free cache list.
                self.mseg_cache_clear_node(c);
                self.circleq_push_head(CACHE_FREE, c);
                debug_assert!(self.cache_size >= 0);
                if csize != size {
                    self.mseg_destroy(ERTS_MSEG_FLG_2POW, seg + size, csize - size);
                }
                return seg;
            }
        } else if !self.circleq_is_empty(CACHE_UNPOWERED_NODE) {
            let mut best = None;
            let mut bdiff = 0;
            let bad_max_abs = self.abs_max_cache_bad_fit;
            let bad_max_rel = self.rel_max_cache_bad_fit;
            let mut c = self.circleq_head(CACHE_UNPOWERED_NODE);
            while c != CACHE_UNPOWERED_NODE {
                let next = self.cache[c].next as usize;
                let csize = self.cache[c].size;
                if csize >= size {
                    if (csize - size).wrapping_mul(100) < bad_max_rel.wrapping_mul(size)
                        && csize - size < bad_max_abs
                    {
                        let seg = self.cache[c].seg;
                        self.circleq_remove(c);
                        self.cache_size -= 1;
                        self.cache_hits += 1;
                        self.mseg_cache_clear_node(c);
                        self.circleq_push_head(CACHE_FREE, c);
                        *size_p = csize;
                        return seg;
                    } else if best.is_none() || csize - size < bdiff {
                        best = Some(c);
                        bdiff = csize - size;
                    }
                }
                c = next;
            }
            // No cached segment met our criteria, use the best one found and trim it.
            if let Some(best) = best {
                let (seg, csize) = (self.cache[best].seg, self.cache[best].size);
                debug_assert!(seg != 0 && csize > 0);
                self.cache_hits += 1;
                // Use the current cache placement for the remaining segment space.
                self.cache[best].seg = seg + size;
                self.cache[best].size = csize - size;
                *size_p = size;
                return seg;
            }
        }
        0
    }

    // Port of erl_mseg.c (mseg_drop_one_cache_size), OTP-29.1.1.
    fn mseg_drop_one_cache_size(&mut self, flags: u32, head: usize) -> usize {
        let c = self.circleq_tail(head);
        self.circleq_remove(c);
        let (seg, size) = (self.cache[c].seg, self.cache[c].size);
        self.mseg_destroy(flags, seg, size);
        self.mseg_cache_clear_node(c);
        self.circleq_push_head(CACHE_FREE, c);
        self.segments.current.watermark = self.segments.current.watermark.wrapping_sub(1);
        self.cache_size -= 1;
        debug_assert!(self.cache_size >= 0);
        self.cache_size as usize
    }

    // Port of erl_mseg.c (mseg_drop_cache_size), OTP-29.1.1.
    fn mseg_drop_cache_size(&mut self, flags: u32, head: usize) -> usize {
        while !self.circleq_is_empty(head) {
            let c = self.circleq_tail(head);
            self.circleq_remove(c);
            let (seg, size) = (self.cache[c].seg, self.cache[c].size);
            self.mseg_destroy(flags, seg, size);
            self.mseg_cache_clear_node(c);
            self.circleq_push_head(CACHE_FREE, c);
            self.segments.current.watermark = self.segments.current.watermark.wrapping_sub(1);
            self.cache_size -= 1;
        }
        debug_assert!(self.cache_size >= 0);
        self.cache_size as usize
    }

    // Port of erl_mseg.c (mseg_check_cache), OTP-29.1.1.
    fn mseg_check_cache(&mut self) -> usize {
        for i in 0..CACHE_AREAS {
            if !self.circleq_is_empty(cache_powered_node(i)) {
                return self.mseg_drop_one_cache_size(ERTS_MSEG_FLG_2POW, cache_powered_node(i));
            }
        }
        if !self.circleq_is_empty(CACHE_UNPOWERED_NODE) {
            return self.mseg_drop_one_cache_size(ERTS_MSEG_FLG_NONE, CACHE_UNPOWERED_NODE);
        }
        0
    }

    // Port of erl_mseg.c (mseg_cache_check), the part under ERTS_MSEG_LOCK, OTP-29.1.1.
    fn mseg_cache_check(&mut self) {
        let empty_cache = self.mseg_check_cache() == 0;
        // If all caches are empty, remove the aux-work callback.
        if empty_cache {
            self.is_cache_check_scheduled = false;
            erts_set_aux_work_timeout(self.ix, ERTS_SSI_AUX_WORK_MSEG_CACHE_CHECK, false);
        }
        self.calls.check_cache.inc();
    }

    // Port of erl_mseg.c (mseg_clear_cache), the part under ERTS_MSEG_LOCK, OTP-29.1.1.
    fn mseg_clear_cache(&mut self) {
        // Drop pow2 caches.
        for i in 0..CACHE_AREAS {
            if self.circleq_is_empty(cache_powered_node(i)) {
                continue;
            }
            self.mseg_drop_cache_size(ERTS_MSEG_FLG_2POW, cache_powered_node(i));
            debug_assert!(self.circleq_is_empty(cache_powered_node(i)));
        }
        // Drop varied caches.
        if !self.circleq_is_empty(CACHE_UNPOWERED_NODE) {
            self.mseg_drop_cache_size(ERTS_MSEG_FLG_NONE, CACHE_UNPOWERED_NODE);
        }
        debug_assert!(self.circleq_is_empty(CACHE_UNPOWERED_NODE));
        debug_assert_eq!(self.cache_size, 0);
        self.calls.clear_cache.inc();
    }

    // Port of erl_mseg.c (mseg_alloc), OTP-29.1.1.
    fn mseg_alloc(&mut self, size_p: &mut usize, flags: u32, opt: &ErtsMsegOpt) -> usize {
        self.calls.alloc.inc();
        let mut size = if !mseg_flg_is_2pow(flags) {
            pagealigned_ceiling(*size_p)
        } else {
            let size = aligned_ceiling(*size_p);
            // Cache optim (if applicable).
            if is_2pow(size) { size } else { ceil_2pow(size) }
        };
        let mut seg = 0;
        if opt.cache && self.cache_size > 0 {
            seg = self.cache_get_segment(&mut size, flags);
        }
        if seg == 0 {
            seg = self.mseg_create(flags, &mut size);
        }
        if seg == 0 {
            *size_p = 0;
        } else {
            *size_p = size;
            self.alloc_stat(size);
        }
        seg
    }

    // Port of erl_mseg.c (mseg_dealloc), OTP-29.1.1.
    fn mseg_dealloc(&mut self, seg: usize, size: usize, flags: u32, opt: &ErtsMsegOpt) {
        self.dealloc_stat(size);
        if opt.cache && self.cache_bless_segment(seg, size, flags) {
            self.schedule_cache_check();
        } else {
            self.mseg_destroy(flags, seg, size);
        }
        self.calls.dealloc.inc();
    }

    // Port of erl_mseg.c (mseg_realloc), OTP-29.1.1.
    fn mseg_realloc(
        &mut self,
        seg: usize,
        old_size: usize,
        new_size_p: &mut usize,
        flags: u32,
        opt: &ErtsMsegOpt,
    ) -> usize {
        // Just allocate a new segment if we didn't have one before.
        if seg == 0 || old_size == 0 {
            let new_seg = self.mseg_alloc(new_size_p, flags, opt);
            self.calls.alloc.dec();
            return new_seg;
        }
        // Dealloc the old segment if the new one is of size 0.
        if *new_size_p == 0 {
            self.mseg_dealloc(seg, old_size, flags, opt);
            self.calls.dealloc.dec();
            return 0;
        }
        let mut new_seg = seg;
        let mut new_size = if !mseg_flg_is_2pow(flags) {
            pagealigned_ceiling(*new_size_p)
        } else {
            let size = aligned_ceiling(*new_size_p);
            if is_2pow(size) { size } else { ceil_2pow(size) }
        };
        if new_size > old_size {
            if opt.preserv {
                new_seg = self.mseg_recreate(flags, seg, old_size, &mut new_size);
                if new_seg == 0 {
                    new_size = old_size;
                }
            } else {
                self.mseg_dealloc(seg, old_size, flags, opt);
                new_seg = self.mseg_alloc(&mut new_size, flags, opt);
                if new_seg == 0 {
                    new_size = 0;
                }
            }
        } else if new_size < old_size {
            let shrink_sz = old_size - new_size;
            // +M<S>rsbcst <ratio>
            if shrink_sz < opt.abs_shrink_th
                && shrink_sz.wrapping_mul(100) < opt.rel_shrink_th.wrapping_mul(old_size)
            {
                new_size = old_size;
            } else {
                new_seg = self.mseg_recreate(flags, seg, old_size, &mut new_size);
                if new_seg == 0 {
                    new_size = old_size;
                }
            }
        }
        self.calls.realloc.inc();
        debug_assert!(!mseg_flg_is_2pow(flags) || is_2pow(new_size));
        *new_size_p = new_size;
        self.realloc_stat(old_size, new_size);
        new_seg
    }

    // Port of erl_mseg.c (info_status: the max_ever update and begin_new_max_period), with
    // the options of info_options and the calls of info_calls, OTP-29.1.1.
    fn info(&mut self, begin_new_max_period: bool) -> InstanceInfo {
        let config = self.options();
        let s = &mut self.segments;
        if s.max_ever.no < s.max.no {
            s.max_ever.no = s.max.no;
        }
        if s.max_ever.sz < s.max.sz {
            s.max_ever.sz = s.max.sz;
        }
        let info = InstanceInfo {
            instance: self.ix,
            version: ERTS_MSEG_VSN_STR,
            config,
            status: SegmentStatus {
                cached_segments: self.cache_size as usize,
                cache_hits: self.cache_hits as u64,
                segments_current: s.current.no,
                segments_max: s.max.no,
                segments_max_ever: s.max_ever.no,
                segments_watermark: s.current.watermark,
                size_current: s.current.sz,
                size_max: s.max.sz,
                size_max_ever: s.max_ever.sz,
            },
            calls: self.calls,
        };
        if begin_new_max_period {
            s.max.no = s.current.no;
            s.max.sz = s.current.sz;
        }
        info
    }

    // Port of erl_mseg.c (info_options), OTP-29.1.1.
    fn options(&self) -> CacheConfig {
        CacheConfig {
            absolute_bad_fit: self.abs_max_cache_bad_fit,
            relative_bad_fit: self.rel_max_cache_bad_fit,
            max_cache_size: self.max_cache_size,
        }
    }

    // Port of erl_mseg.c (mem_cache_init), OTP-29.1.1.
    fn mem_cache_init(&mut self) {
        // Clear all cache headers.
        self.mseg_cache_clear_node(CACHE_FREE);
        self.mseg_cache_clear_node(CACHE_UNPOWERED_NODE);
        for i in 0..CACHE_AREAS {
            self.mseg_cache_clear_node(cache_powered_node(i));
        }
        // Populate the cache free list.
        debug_assert!(self.max_cache_size <= MAX_CACHE_SIZE);
        for i in 0..self.max_cache_size {
            self.mseg_cache_clear_node(i);
            self.circleq_push_head(CACHE_FREE, i);
        }
        self.cache_size = 0;
        self.cache_hits = 0;
        self.segments = Segments::default();
    }
}

/// `ERTS_MSEG_VSN_STR` (erl_mseg.c).
const ERTS_MSEG_VSN_STR: &str = "0.9";

/// `erts_mseg_init`: the global instance, one per scheduler (`nos`, not thread safe) and one
/// per dirty alloc instance (`ndai`), after the default and literal mappers.
// Port of erts/emulator/sys/common/erl_mseg.c (erts_mseg_init), OTP-29.1.1.
pub(crate) fn erts_mseg_init(init: &ErtsMsegInit) {
    // Global instance, scheduler specific instances, dirty alloc instances.
    let no_mseg_allocators = 1 + init.nos + init.ndai;
    crate::mmap::erts_mmap_init(&ERTS_DFLT_MMAPPER, &init.dflt_mmap);
    crate::mmap::erts_mmap_init(&crate::mmap::ERTS_LITERAL_MMAPPER, &init.literal_mmap);
    let page = page_size();
    if !is_2pow(page) {
        eprintln!("erts_mseg: Unexpected sys_page_size {page}");
        std::process::abort();
    }
    debug_assert!(MSEG_ALIGNED_SIZE.is_multiple_of(page) || page.is_multiple_of(MSEG_ALIGNED_SIZE));
    aligned_mseg_allctr_init(no_mseg_allocators, |i| {
        let is_thread_safe = !(i != 0 && i <= init.nos);
        let mut ma = ErtsMsegAllctrState {
            ix: i,
            is_init_done: false,
            is_cache_check_scheduled: false,
            cache: [CacheT {
                size: 0,
                seg: 0,
                next: 0,
                prev: 0,
            }; CACHE_NODES],
            cache_size: 0,
            cache_hits: 0,
            segments: Segments::default(),
            abs_max_cache_bad_fit: init.cache.absolute_bad_fit,
            rel_max_cache_bad_fit: init.cache.relative_bad_fit,
            max_cache_size: init.cache.max_cache_size.min(MAX_CACHE_SIZE),
            calls: MsegCalls::default(),
        };
        ma.mem_cache_init();
        (is_thread_safe, ma)
    });
}

/// `erts_mseg_alloc_opt` (erl_mseg.h): a segment of at least `*size_p` bytes from the instance
/// `opt` selects; `*size_p` becomes its size. 0 (`NULL`) when no memory could be mapped.
// Port of erl_mseg.c (erts_mseg_alloc_opt), OTP-29.1.1.
pub fn erts_mseg_alloc_opt(size_p: &mut usize, flags: u32, opt: &ErtsMsegOpt) -> usize {
    mseg_locked(erts_mseg_allctr_opt(opt), |ma| {
        ma.mseg_alloc(size_p, flags, opt)
    })
}

/// `erts_mseg_alloc` (erl_mseg.h): [`erts_mseg_alloc_opt`] with `erts_mseg_default_opt`.
pub fn erts_mseg_alloc(size_p: &mut usize, flags: u32) -> usize {
    erts_mseg_alloc_opt(size_p, flags, &ERTS_MSEG_DEFAULT_OPT)
}

/// `erts_mseg_dealloc_opt` (erl_mseg.h): cache or unmap the segment `seg` of `size` bytes.
// Port of erl_mseg.c (erts_mseg_dealloc_opt), OTP-29.1.1.
pub fn erts_mseg_dealloc_opt(seg: usize, size: usize, flags: u32, opt: &ErtsMsegOpt) {
    mseg_locked(erts_mseg_allctr_opt(opt), |ma| {
        ma.mseg_dealloc(seg, size, flags, opt)
    });
}

/// `erts_mseg_dealloc` (erl_mseg.h).
pub fn erts_mseg_dealloc(seg: usize, size: usize, flags: u32) {
    erts_mseg_dealloc_opt(seg, size, flags, &ERTS_MSEG_DEFAULT_OPT);
}

/// `erts_mseg_realloc_opt` (erl_mseg.h): resize `seg`; `*new_size_p` becomes the new size.
/// 0 (`NULL`) when the segment could not be resized (it is then unchanged) or was freed.
// Port of erl_mseg.c (erts_mseg_realloc_opt), OTP-29.1.1.
pub fn erts_mseg_realloc_opt(
    seg: usize,
    old_size: usize,
    new_size_p: &mut usize,
    flags: u32,
    opt: &ErtsMsegOpt,
) -> usize {
    mseg_locked(erts_mseg_allctr_opt(opt), |ma| {
        ma.mseg_realloc(seg, old_size, new_size_p, flags, opt)
    })
}

/// `erts_mseg_realloc` (erl_mseg.h).
pub fn erts_mseg_realloc(seg: usize, old_size: usize, new_size_p: &mut usize, flags: u32) -> usize {
    erts_mseg_realloc_opt(seg, old_size, new_size_p, flags, &ERTS_MSEG_DEFAULT_OPT)
}

/// `erts_mseg_no` (erl_mseg.h): the segments currently allocated by the instance `opt` selects.
// Port of erl_mseg.c (erts_mseg_no), OTP-29.1.1.
pub fn erts_mseg_no(opt: &ErtsMsegOpt) -> usize {
    mseg_locked(erts_mseg_allctr_opt(opt), |ma| ma.segments.current.no)
}

/// `erts_mseg_unit_size` (erl_mseg.h).
pub fn erts_mseg_unit_size() -> usize {
    MSEG_ALIGNED_SIZE
}

/// `erts_mseg_clear_cache` (erl_mseg.h): destroy the cached segments of the calling thread's
/// instance and of instance 0.
// Port of erl_mseg.c (erts_mseg_clear_cache, mseg_clear_cache), OTP-29.1.1.
pub fn erts_mseg_clear_cache() {
    mseg_locked(erts_mseg_allctr_ss(), ErtsMsegAllctrState::mseg_clear_cache);
    mseg_locked(
        erts_mseg_allctr_ix(0),
        ErtsMsegAllctrState::mseg_clear_cache,
    );
}

/// `erts_mseg_cache_check`: the aux-work callback dropping one cached segment of the calling
/// scheduler's instance.
// Port of erl_mseg.c (erts_mseg_cache_check, mseg_cache_check), OTP-29.1.1.
pub fn erts_mseg_cache_check() {
    mseg_locked(erts_mseg_allctr_ss(), ErtsMsegAllctrState::mseg_cache_check);
}

/// `erts_mseg_late_init`: enables cache checks for the instance of the initializing thread.
// Port of erl_mseg.c (erts_mseg_late_init), OTP-29.1.1.
pub fn erts_mseg_late_init() {
    mseg_locked(erts_mseg_allctr_ss(), |ma| {
        ma.is_init_done = true;
        // tot_cache_size(ma)
        if ma.cache_size != 0 {
            ma.schedule_cache_check();
        }
    });
}

/// `erts_mseg_info(ix, ..., begin_max_per, ...)`: version, options, status and calls of
/// instance `ix`; `begin_max_per` starts a new max period.
// Port of erl_mseg.c (erts_mseg_info, info_memkind, info_status), OTP-29.1.1.
pub fn erts_mseg_info(ix: usize, begin_max_per: bool) -> InstanceInfo {
    mseg_locked(erts_mseg_allctr_ix(ix), |ma| ma.info(begin_max_per))
}

/// `erts_mseg_info_options(ix, ...)`: the `amcbf`, `rmcbf` and `mcs` options of instance `ix`.
// Port of erl_mseg.c (erts_mseg_info_options, info_options), OTP-29.1.1.
pub fn erts_mseg_info_options(ix: usize) -> CacheConfig {
    // erts reads the constant options without ERTS_MSEG_LOCK; they are set once at init.
    mseg_locked(erts_mseg_allctr_ix(ix), |ma| ma.options())
}

/// `erts_mseg_test(op, a1, a2, a3)`: the segment ops of `allocator_test.h`, `a1`/`a3` being
/// `UWord *` sizes the op updates.
// Port of erts/emulator/sys/common/erl_mseg.c (erts_mseg_test), OTP-29.1.1.
pub fn erts_mseg_test(op: usize, a1: usize, a2: usize, a3: usize) -> usize {
    let size_word = |size_p: usize| crate::raw::WordView::new(size_p as *mut u64, 1);
    match op {
        0x400 => 1,
        0x401 => {
            let mut size = size_word(a1).read_word(0).expect("size_p") as usize;
            let seg = erts_mseg_alloc(&mut size, ERTS_MSEG_FLG_NONE);
            size_word(a1).write_word(0, size as u64);
            seg
        }
        0x402 => {
            erts_mseg_dealloc(a1, a2, ERTS_MSEG_FLG_NONE);
            0
        }
        0x403 => {
            let mut new_size = size_word(a3).read_word(0).expect("new_size_p") as usize;
            let seg = erts_mseg_realloc(a1, a2, &mut new_size, ERTS_MSEG_FLG_NONE);
            size_word(a3).write_word(0, new_size as u64);
            seg
        }
        0x404 => {
            erts_mseg_clear_cache();
            0
        }
        0x405 => erts_mseg_no(&ERTS_MSEG_DEFAULT_OPT),
        // `tot_cache_size(ERTS_MSEG_ALLCTR_IX(0))` under its lock.
        0x406 => mseg_locked(erts_mseg_allctr_ix(0), |ma| ma.cache_size as usize),
        _ => panic!("erts_mseg_test: op {op:#x} is not supported"),
    }
}
