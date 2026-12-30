//! Port of erts/emulator/sys/common/erl_mmap.c and erl_mmap.h, OTP-29.1.1: `ErtsMemMapper`,
//! `erts_mmap`, `erts_munmap`, `erts_mremap`, `erts_mmap_init`, `erts_mmap_info`,
//! `erts_mmap_info_options`.

pub use crate::raw::mmap::ErtsMemMapper;
use crate::raw::mmap::{
    Descriptor, ErtsMemMapperGuard, FreeSegMap, Order, os_mmap, os_mmap_aligned, os_mmap_virtual,
    os_munmap, os_reserve_physical, os_unreserve_physical, sys_memcpy,
};
use crate::raw::{ERTS_MMAP_SUPERALIGNED_SIZE, page_size};
use arinsal_thr_progress::erts_cache_aligned;
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

/// `ERTS_MMAPFLG_OS_ONLY`.
pub const ERTS_MMAPFLG_OS_ONLY: u32 = 1 << 0;
/// `ERTS_MMAPFLG_SUPERCARRIER_ONLY`.
pub const ERTS_MMAPFLG_SUPERCARRIER_ONLY: u32 = 1 << 1;
/// `ERTS_MMAPFLG_SUPERALIGNED`.
pub const ERTS_MMAPFLG_SUPERALIGNED: u32 = 1 << 2;

/// `ERTS_LITERAL_VIRTUAL_AREA_SIZE`.
const ERTS_LITERAL_VIRTUAL_AREA_SIZE: usize = 1024 * 1024 * 1024;

/// `ErtsMMapInit` without `virtual_range` and `predefined_area`, which no OTP 29.1.1 caller
/// sets (both stay `{NULL, NULL}` in `ERTS_MMAP_INIT_*_INITER`).
// Port of erts/emulator/sys/common/erl_mmap.h (ErtsMMapInit), OTP-29.1.1.
#[derive(Clone, Copy, Debug)]
pub(crate) struct ErtsMMapInit {
    /// super carrier size
    pub(crate) scs: usize,
    /// super carrier only?
    pub(crate) sco: bool,
    /// super carrier reserved free segment descriptors
    pub(crate) scrfsd: usize,
    /// super carrier reserve physical memory
    pub(crate) scrpm: bool,
    /// try to use large pages?
    pub(crate) lp: bool,
}

/// `ERTS_MMAP_INIT_DEFAULT_INITER`.
pub(crate) const ERTS_MMAP_INIT_DEFAULT_INITER: ErtsMMapInit = ErtsMMapInit {
    scs: 0,
    sco: true,
    scrfsd: 1 << 16,
    scrpm: true,
    lp: false,
};
/// `ERTS_MMAP_INIT_LITERAL_INITER`.
pub(crate) const ERTS_MMAP_INIT_LITERAL_INITER: ErtsMMapInit = ErtsMMapInit {
    scs: ERTS_LITERAL_VIRTUAL_AREA_SIZE,
    sco: true,
    scrfsd: 1 << 10,
    scrpm: false,
    lp: false,
};

/// The `ErtsMemMapper` fields `erts_mmap_init` sets and the rest of erl_mmap.c reads without
/// `mm->mtx`.
pub(crate) struct ErtsMemMapperFixed {
    /// `mm->reserve_physical`.
    pub(crate) reserve_physical: fn(usize, usize) -> bool,
    /// `mm->unreserve_physical`.
    pub(crate) unreserve_physical: fn(usize, usize),
    /// `mm->supercarrier`.
    pub(crate) supercarrier: bool,
    /// `mm->no_os_mmap`.
    pub(crate) no_os_mmap: bool,
    /// `mm->sa.bot`: start of the supercarrier's segment space.
    pub(crate) sa_bot: usize,
    /// `mm->sua.top`: end of the supercarrier.
    pub(crate) sua_top: usize,
    /// `mm->desc.reserved`.
    pub(crate) desc_reserved: usize,
    /// `mm->size.supercarrier.total`.
    pub(crate) size_supercarrier_total: usize,
}

impl ErtsMemMapperFixed {
    pub(crate) const ZERO: Self = Self {
        reserve_physical: reserve_noop,
        unreserve_physical: unreserve_noop,
        supercarrier: false,
        no_os_mmap: false,
        sa_bot: 0,
        sua_top: 0,
        desc_reserved: 0,
        size_supercarrier_total: 0,
    };
}

/// `mm->desc` without `reserved`.
pub(crate) struct ErtsMmapDesc {
    free_list: usize,
    unused_start: usize,
    unused_end: usize,
    new_area_hint: usize,
}

/// `mm->no`.
pub(crate) struct ErtsMmapNo {
    free_seg_descs: usize,
    free_segs_curr: usize,
    free_segs_max: usize,
}

/// `mm->size.supercarrier.used`.
pub(crate) struct ErtsMmapScUsed {
    total: usize,
    sa: usize,
    sua: usize,
}

/// The `ErtsMemMapper` fields under `mm->mtx`.
pub(crate) struct ErtsMemMapperLocked {
    /// `mm->sua.bot`.
    sua_bot: usize,
    /// `mm->sua.map`.
    sua_map: FreeSegMap,
    /// `mm->sa.top`.
    sa_top: usize,
    /// `mm->sa.map`.
    sa_map: FreeSegMap,
    desc: ErtsMmapDesc,
    no: ErtsMmapNo,
    /// `mm->size.supercarrier.used`.
    used: ErtsMmapScUsed,
}

impl ErtsMemMapperLocked {
    pub(crate) const ZERO: Self = Self {
        sua_bot: 0,
        sua_map: FreeSegMap::new(Order::SizeReverseAddress),
        sa_top: 0,
        sa_map: FreeSegMap::new(Order::SuperalignedSizeAddress),
        desc: ErtsMmapDesc {
            free_list: 0,
            unused_start: 0,
            unused_end: 0,
            new_area_hint: 0,
        },
        no: ErtsMmapNo {
            free_seg_descs: 0,
            free_segs_curr: 0,
            free_segs_max: 0,
        },
        used: ErtsMmapScUsed {
            total: 0,
            sa: 0,
            sua: 0,
        },
    };

    fn map(&mut self, sa: bool) -> &mut FreeSegMap {
        if sa {
            &mut self.sa_map
        } else {
            &mut self.sua_map
        }
    }

    // ERTS_MMAP_SIZE_SC_SA_INC / ERTS_MMAP_SIZE_SC_SUA_INC
    fn size_sc_inc(&mut self, sa: bool, sz: usize) {
        self.used.total += sz;
        if sa {
            self.used.sa += sz;
        } else {
            self.used.sua += sz;
        }
    }

    // ERTS_MMAP_SIZE_SC_SA_DEC / ERTS_MMAP_SIZE_SC_SUA_DEC
    fn size_sc_dec(&mut self, sa: bool, sz: usize) {
        debug_assert!(self.used.total >= sz);
        self.used.total -= sz;
        if sa {
            debug_assert!(self.used.sa >= sz);
            self.used.sa -= sz;
        } else {
            debug_assert!(self.used.sua >= sz);
            self.used.sua -= sz;
        }
    }

    // Port of erl_mmap.c (add_free_desc_area), OTP-29.1.1.
    fn add_free_desc_area(&mut self, start: usize, end: usize) {
        if Descriptor::SIZE <= end - start {
            let mut no = 1;
            let mut prev_desc = Descriptor::at(start);
            prev_desc.set_start(self.desc.free_list);
            let mut desc = start + Descriptor::SIZE;
            let mut desc_end = start + 2 * Descriptor::SIZE;
            while desc_end <= end {
                Descriptor::at(desc).set_start(prev_desc.address());
                prev_desc = Descriptor::at(desc);
                desc = desc_end;
                desc_end += Descriptor::SIZE;
                no += 1;
            }
            self.desc.free_list = prev_desc.address();
            self.no.free_seg_descs += no;
        }
    }

    // Port of erl_mmap.c (add_unused_free_desc_area), OTP-29.1.1.
    fn add_unused_free_desc_area(&mut self) -> Option<Descriptor> {
        if self.desc.unused_start == 0 {
            return None;
        }
        let page = page_size();
        let ptr = self.desc.unused_start + page;
        self.add_free_desc_area(self.desc.unused_start, ptr);
        if self.desc.unused_end - ptr >= page {
            self.desc.unused_start = ptr;
        } else {
            self.desc.unused_end = 0;
            self.desc.unused_start = 0;
        }
        Some(Descriptor::at(self.desc.free_list))
    }

    // Port of erl_mmap.c (alloc_desc), OTP-29.1.1.
    fn alloc_desc(&mut self) -> Option<Descriptor> {
        let res = if self.desc.free_list != 0 {
            Descriptor::at(self.desc.free_list)
        } else {
            self.add_unused_free_desc_area()?
        };
        self.desc.free_list = res.start();
        debug_assert!(self.no.free_segs_curr < self.no.free_seg_descs);
        self.no.free_segs_curr += 1;
        if self.no.free_segs_max < self.no.free_segs_curr {
            self.no.free_segs_max = self.no.free_segs_curr;
        }
        Some(res)
    }

    // Port of erl_mmap.c (free_desc), OTP-29.1.1.
    fn free_desc(&mut self, desc: Descriptor) {
        desc.set_start(self.desc.free_list);
        self.desc.free_list = desc.address();
        debug_assert!(self.no.free_segs_curr > 0);
        self.no.free_segs_curr -= 1;
    }

    /// `delete_free_seg(map, desc); free_desc(mm, desc);`
    fn delete_and_free(&mut self, sa: bool, desc: Descriptor) {
        self.map(sa).delete(desc);
        self.free_desc(desc);
    }
}

// Port of erl_mmap.c (reserve_noop), OTP-29.1.1.
fn reserve_noop(_ptr: usize, _size: usize) -> bool {
    true
}

// Port of erl_mmap.c (unreserve_noop), OTP-29.1.1.
fn unreserve_noop(_ptr: usize, _size: usize) {}

erts_cache_aligned! {
    /// `erts_dflt_mmapper`.
    pub static ERTS_DFLT_MMAPPER: ErtsMemMapper = ErtsMemMapper::new();
}
erts_cache_aligned! {
    /// `erts_literal_mmapper`.
    pub static ERTS_LITERAL_MMAPPER: ErtsMemMapper = ErtsMemMapper::new();
}
// `erts_literals_start`, `erts_literals_size`.
static ERTS_LITERALS_START: AtomicUsize = AtomicUsize::new(0);
static ERTS_LITERALS_SIZE: AtomicUsize = AtomicUsize::new(0);

/// `(erts_literals_start, erts_literals_size)` for `erts_is_in_literal_range`.
// Port of erts/emulator/beam/erl_alloc.h (erts_is_in_literal_range), OTP-29.1.1.
#[inline(always)]
pub fn literals_range() -> (usize, usize) {
    (
        ERTS_LITERALS_START.load(Relaxed),
        ERTS_LITERALS_SIZE.load(Relaxed),
    )
}

/// `ERTS_PAGEALIGNED_CEILING`.
#[inline]
fn pagealigned_ceiling(x: usize) -> usize {
    let mask = page_size() - 1;
    x.wrapping_add(mask) & !mask
}

/// `ERTS_SUPERALIGNED_CEILING`.
#[inline]
fn superaligned_ceiling(x: usize) -> usize {
    const MASK: usize = ERTS_MMAP_SUPERALIGNED_SIZE - 1;
    x.wrapping_add(MASK) & !MASK
}

/// `ERTS_MMAP_IN_SUPERCARRIER(PTR)`.
#[inline]
fn in_supercarrier(mm: &ErtsMemMapper, ptr: usize) -> bool {
    let fixed = mm.fixed();
    ptr.wrapping_sub(fixed.sa_bot) < fixed.sua_top.wrapping_sub(fixed.sa_bot)
}

/// `ERTS_MMAP_IN_SUPERALIGNED_AREA(PTR)`, with `mm->mtx` held.
#[inline]
fn in_superaligned_area(mm: &ErtsMemMapper, l: &ErtsMemMapperLocked, ptr: usize) -> bool {
    let sa_bot = mm.fixed().sa_bot;
    ptr.wrapping_sub(sa_bot) < l.sa_top.wrapping_sub(sa_bot)
}

/// Whether the mapped pages at `a` and at `b` can be parts of one segment: both outside of the
/// supercarrier or in the same of its areas.
pub fn erts_mmap_same_area(mm: &'static ErtsMemMapper, a: usize, b: usize) -> bool {
    if !mm.fixed().supercarrier {
        return true;
    }
    match (in_supercarrier(mm, a), in_supercarrier(mm, b)) {
        (true, true) => {
            let l = mm.lock();
            in_superaligned_area(mm, &l, a) == in_superaligned_area(mm, &l, b)
        }
        (a, b) => a == b,
    }
}

// Port of erl_mmap.c (alloc_desc_insert_free_seg), OTP-29.1.1.
fn alloc_desc_insert_free_seg(
    mm: &ErtsMemMapper,
    l: &mut ErtsMemMapperLocked,
    sa: bool,
    start: usize,
    end: usize,
) -> usize {
    if let Some(desc) = l.alloc_desc() {
        l.map(sa).insert(desc, start, end);
        return 0;
    }
    let fixed = mm.fixed();
    let page = page_size();

    // Ahh; ran out of free segment descriptors. First try to map a new page...
    if !fixed.no_os_mmap {
        let ptr = os_mmap(l.desc.new_area_hint, page);
        if ptr != 0 {
            l.desc.new_area_hint = ptr + page;
            mm.os_used.fetch_add(page, Relaxed);
            l.add_free_desc_area(ptr, ptr + page);
            let desc = l.alloc_desc().expect("free segment descriptor");
            l.map(sa).insert(desc, start, end);
            return 0;
        }
    }

    // ...then try to find a good place in the supercarrier...
    let mut da_sa = false;
    let mut desc = l.sua_map.lookup(page);
    if let Some(d) = desc {
        if (fixed.reserve_physical)(d.start(), page) {
            l.size_sc_inc(false, page);
        } else {
            desc = None;
        }
    } else {
        da_sa = true;
        desc = l.sa_map.lookup(page);
        if let Some(d) = desc {
            if (fixed.reserve_physical)(d.start(), page) {
                l.size_sc_inc(true, page);
            } else {
                desc = None;
            }
        }
    }
    if let Some(d) = desc {
        let da_end = d.start() + page;
        l.add_free_desc_area(d.start(), da_end);
        if da_end != d.end() {
            l.map(da_sa).resize(d, da_end, d.end());
        } else {
            l.delete_and_free(da_sa, d);
        }
        let desc = l.alloc_desc().expect("free segment descriptor");
        l.map(sa).insert(desc, start, end);
        return 0;
    }

    // ... and then as last resort use the first page of the free segment we are trying to
    // insert for free descriptors.
    let ptr = start + page;
    debug_assert!(ptr <= end);
    l.add_free_desc_area(start, ptr);
    if ptr != end {
        let desc = l.alloc_desc().expect("free segment descriptor");
        l.map(sa).insert(desc, ptr, end);
    }
    page
}

/// `erts_mmap(mm, flags, sizep)`: a mapping of at least `*sizep` bytes; `*sizep` becomes its
/// size. 0 (and `*sizep == 0`) on failure.
// Port of erts/emulator/sys/common/erl_mmap.c (erts_mmap), OTP-29.1.1.
pub fn erts_mmap(mm: &'static ErtsMemMapper, flags: u32, sizep: &mut usize) -> usize {
    let fixed = mm.fixed();
    let mut asize = pagealigned_ceiling(*sizep);

    // Map in premapped supercarrier
    if fixed.supercarrier && flags & ERTS_MMAPFLG_OS_ONLY == 0 {
        let superaligned = flags & ERTS_MMAPFLG_SUPERALIGNED != 0;
        let mut l = mm.lock();
        match supercarrier_mmap(mm, &mut l, superaligned, &mut asize) {
            ScMmap::Success(seg) => {
                drop(l);
                *sizep = asize;
                return seg;
            }
            ScMmap::ReserveFailure => {
                drop(l);
                *sizep = 0;
                return 0;
            }
            ScMmap::NoSpace => drop(l),
        }
    }

    // Map using OS primitives
    if flags & ERTS_MMAPFLG_SUPERCARRIER_ONLY == 0 && !fixed.no_os_mmap {
        let seg = if flags & ERTS_MMAPFLG_SUPERALIGNED == 0 {
            os_mmap(0, asize)
        } else {
            asize = superaligned_ceiling(*sizep);
            os_mmap_aligned(asize, ERTS_MMAP_SUPERALIGNED_SIZE)
        };
        if seg != 0 {
            mm.os_used.fetch_add(asize, Relaxed);
            *sizep = asize;
            return seg;
        }
    }
    *sizep = 0;
    0
}

enum ScMmap {
    Success(usize),
    ReserveFailure,
    NoSpace,
}

/// The supercarrier half of `erts_mmap`, under `mm->mtx`: `supercarrier_success`,
/// `supercarrier_reserve_failure`, or falling through to the OS.
fn supercarrier_mmap(
    mm: &ErtsMemMapper,
    l: &mut ErtsMemMapperGuard,
    superaligned: bool,
    asizep: &mut usize,
) -> ScMmap {
    let fixed = mm.fixed();
    let mut asize = *asizep;
    if !superaligned {
        if let Some(desc) = l.sua_map.lookup(asize) {
            let seg = desc.start();
            let end = seg + asize;
            if !(fixed.reserve_physical)(seg, asize) {
                return ScMmap::ReserveFailure;
            }
            if desc.end() == end {
                l.delete_and_free(false, desc);
            } else {
                debug_assert!(end < desc.end());
                let desc_end = desc.end();
                l.sua_map.resize(desc, end, desc_end);
            }
            l.size_sc_inc(false, asize);
            return ScMmap::Success(seg);
        }

        if asize <= l.sua_bot - l.sa_top {
            if !(fixed.reserve_physical)(l.sua_bot - asize, asize) {
                return ScMmap::ReserveFailure;
            }
            l.sua_bot -= asize;
            let seg = l.sua_bot;
            l.size_sc_inc(false, asize);
            return ScMmap::Success(seg);
        }
    }

    asize = superaligned_ceiling(asize);
    *asizep = asize;

    if let Some(desc) = l.sa_map.lookup(asize) {
        let mut start = desc.start();
        let seg = superaligned_ceiling(start);
        let end = seg + asize;
        if !(fixed.reserve_physical)(start, end - start) {
            return ScMmap::ReserveFailure;
        }
        l.size_sc_inc(true, asize);
        if desc.end() == end {
            if start != seg {
                l.sa_map.resize(desc, start, seg);
            } else {
                l.delete_and_free(true, desc);
            }
        } else {
            debug_assert!(end < desc.end());
            let desc_end = desc.end();
            l.sa_map.resize(desc, end, desc_end);
            if start != seg {
                // erl_mmap.c gives these pages to `sua.map`, here and where `sa.top` moves
                // below, though they lie in the superaligned area (the branch above keeps them
                // in `sa.map`). erts_munmap picks the map by the address, so they never met
                // their free neighbours again, `sa.top` could not go below them, a segment made
                // of them was counted by one area when mapped and by the other when unmapped,
                // and a free segment lay before `sua.bot` (ERTS_MMAP_ASSERT(!prev)). Here they
                // stay in the map of their area.
                start += alloc_desc_insert_free_seg(mm, l, true, start, seg);
                if start != seg {
                    (fixed.unreserve_physical)(start, seg - start);
                }
            }
        }
        return ScMmap::Success(seg);
    }

    if superaligned {
        let mut start = l.sa_top;
        let seg = superaligned_ceiling(start);

        if asize + (seg - start) <= l.sua_bot - start {
            let end = seg + asize;
            if !(fixed.reserve_physical)(start, end - start) {
                return ScMmap::ReserveFailure;
            }
            l.sa_top = end;
            l.size_sc_inc(true, asize);
            if start != seg {
                start += alloc_desc_insert_free_seg(mm, l, true, start, seg);
                if start != seg {
                    (fixed.unreserve_physical)(start, seg - start);
                }
            }
            return ScMmap::Success(seg);
        }

        if let Some(desc) = l.sua_map.lookup(asize + ERTS_MMAP_SUPERALIGNED_SIZE) {
            let org_start = desc.start();
            let org_end = desc.end();
            let mut desc = Some(desc);
            let seg = superaligned_ceiling(org_start);
            let mut end = seg + asize;
            if !(fixed.reserve_physical)(seg, org_end - seg) {
                return ScMmap::ReserveFailure;
            }
            l.size_sc_inc(false, asize);
            if org_start != seg {
                debug_assert!(org_start < seg);
                l.sua_map.resize(desc.take().expect("desc"), org_start, seg);
            }
            if end != org_end {
                debug_assert!(end < org_end);
                let ad_sz = match desc {
                    Some(desc) => {
                        l.sua_map.resize(desc, end, org_end);
                        0
                    }
                    None => alloc_desc_insert_free_seg(mm, l, false, end, org_end),
                };
                end += ad_sz;
                if end != org_end {
                    (fixed.unreserve_physical)(end, org_end - end);
                }
            }
            return ScMmap::Success(seg);
        }
    }
    ScMmap::NoSpace
}

/// `erts_munmap(mm, flags, ptr, size)`: release a mapping `erts_mmap`/`erts_mremap` returned.
// Port of erts/emulator/sys/common/erl_mmap.c (erts_munmap), OTP-29.1.1.
pub fn erts_munmap(mm: &'static ErtsMemMapper, _flags: u32, ptr: usize, size: usize) {
    if !in_supercarrier(mm, ptr) {
        debug_assert!(!mm.fixed().no_os_mmap);
        debug_assert!(mm.os_used.load(Relaxed) >= size);
        mm.os_used.fetch_sub(size, Relaxed);
        os_munmap(ptr, size);
        return;
    }
    let fixed = mm.fixed();
    let mut start = ptr;
    let mut end = start + size;
    let mut ad_sz = 0;

    let mut l = mm.lock();
    let sa = in_superaligned_area(mm, &l, ptr);
    let (prev, next) = l.map(sa).adjacent(start, end);
    l.size_sc_dec(sa, size);
    let at_edge = if sa {
        if end == l.sa_top {
            debug_assert!(next.is_none());
            if let Some(prev) = prev {
                start = prev.start();
                l.delete_and_free(true, prev);
            }
            l.sa_top = start;
            true
        } else {
            false
        }
    } else if start == l.sua_bot {
        debug_assert!(prev.is_none());
        if let Some(next) = next {
            end = next.end();
            l.delete_and_free(false, next);
        }
        l.sua_bot = end;
        true
    } else {
        false
    };

    if !at_edge {
        let mut desc = None;
        if let Some(next) = next {
            debug_assert!(end < next.end());
            end = next.end();
            if let Some(prev) = prev {
                l.delete_and_free(sa, next);
                start = prev.start();
                desc = Some(prev);
            } else {
                desc = Some(next);
            }
        } else if let Some(prev) = prev {
            debug_assert!(prev.start() < start);
            start = prev.start();
            desc = Some(prev);
        }
        match desc {
            Some(desc) => l.map(sa).resize(desc, start, end),
            None => ad_sz = alloc_desc_insert_free_seg(mm, &mut l, sa, start, end),
        }
    }

    // supercarrier_success:
    debug_assert!(size >= ad_sz);
    let unres_sz = size - ad_sz;
    if unres_sz != 0 {
        (fixed.unreserve_physical)(ptr + ad_sz, unres_sz);
    }
    drop(l);
}

// Port of erl_mmap.c (remap_move), OTP-29.1.1.
fn remap_move(
    mm: &'static ErtsMemMapper,
    flags: u32,
    ptr: usize,
    old_size: usize,
    sizep: &mut usize,
) -> usize {
    let mut size = *sizep;
    let new_ptr = erts_mmap(mm, flags, &mut size);
    if new_ptr == 0 {
        return 0;
    }
    *sizep = size;
    sys_memcpy(new_ptr, ptr, old_size.min(size));
    erts_munmap(mm, flags, ptr, old_size);
    new_ptr
}

/// `erts_mremap(mm, flags, ptr, old_size, sizep)`: resize in place or move; `*sizep` becomes
/// the new size. 0 on failure, the old mapping kept.
// Port of erts/emulator/sys/common/erl_mmap.c (erts_mremap), OTP-29.1.1.
pub fn erts_mremap(
    mm: &'static ErtsMemMapper,
    flags: u32,
    ptr: usize,
    old_size: usize,
    sizep: &mut usize,
) -> usize {
    let fixed = mm.fixed();
    let superaligned = flags & ERTS_MMAPFLG_SUPERALIGNED != 0;

    if !in_supercarrier(mm, ptr) {
        debug_assert!(!fixed.no_os_mmap);

        if flags & ERTS_MMAPFLG_OS_ONLY == 0 && fixed.supercarrier {
            let new_ptr = remap_move(
                mm,
                ERTS_MMAPFLG_SUPERCARRIER_ONLY | flags,
                ptr,
                old_size,
                sizep,
            );
            if new_ptr != 0 {
                return new_ptr;
            }
        }

        if flags & ERTS_MMAPFLG_SUPERCARRIER_ONLY != 0 {
            return 0;
        }

        let asize = if superaligned {
            let asize = superaligned_ceiling(*sizep);
            if asize == old_size && ptr.is_multiple_of(ERTS_MMAP_SUPERALIGNED_SIZE) {
                *sizep = asize;
                return ptr;
            }
            asize
        } else {
            let asize = pagealigned_ceiling(*sizep);
            if asize == old_size {
                *sizep = asize;
                return ptr;
            }
            asize
        };

        // ERTS_HAVE_GENUINE_OS_MMAP
        if asize < old_size && (!superaligned || ptr.is_multiple_of(ERTS_MMAP_SUPERALIGNED_SIZE)) {
            let new_ptr = ptr + asize;
            let um_sz = ptr + old_size - new_ptr;
            mm.os_used.fetch_sub(um_sz, Relaxed);
            os_munmap(new_ptr, um_sz);
            *sizep = asize;
            return ptr;
        }

        // ERTS_HAVE_OS_MREMAP
        #[cfg(any(target_os = "linux", target_os = "android"))]
        {
            if superaligned {
                return remap_move(mm, flags, ptr, old_size, sizep);
            }
            let new_ptr = crate::raw::mmap::os_mremap(ptr, old_size, asize);
            if new_ptr == 0 {
                // The kernel resizes one mapping only. A segment from the cache of erl_mseg.c can
                // lie in two that it mapped side by side (docs/runtime/segment-cache.md).
                return remap_move(mm, flags, ptr, old_size, sizep);
            }
            if asize > old_size {
                mm.os_used.fetch_add(asize - old_size, Relaxed);
            } else {
                mm.os_used.fetch_sub(old_size - asize, Relaxed);
            }
            *sizep = asize;
            return new_ptr;
        }
    } else {
        // In super carrier
        if flags & ERTS_MMAPFLG_OS_ONLY != 0 {
            return remap_move(mm, flags, ptr, old_size, sizep);
        }

        let asize = if superaligned {
            superaligned_ceiling(*sizep)
        } else {
            pagealigned_ceiling(*sizep)
        };

        let mut l = mm.lock();

        let in_sa = in_superaligned_area(mm, &l, ptr);
        if if in_sa {
            !superaligned && l.sua_map.lookup(asize).is_some()
        } else {
            superaligned && l.sa_map.lookup(asize).is_some()
        } {
            drop(l);
            // Segment currently in wrong area (due to a previous memory shortage), move it to
            // the right area.
            let new_ptr = remap_move(
                mm,
                ERTS_MMAPFLG_SUPERCARRIER_ONLY | flags,
                ptr,
                old_size,
                sizep,
            );
            if new_ptr != 0 {
                return new_ptr;
            }
            // erl_mmap.c returns NULL here ("remap_move() will succeed"), but `mm->mtx` was
            // released after the lookup and another thread can have taken the free segment, or
            // `reserve_physical` refused its pages. `remap_move` then left the segment and
            // `*sizep` as they were, and the segment is resized like one that has no room in the
            // right area (docs/runtime/segment-cache.md).
            l = mm.lock();
        }

        match supercarrier_mremap(mm, &mut l, in_sa, ptr, old_size, asize) {
            ScMremap::Success => {
                drop(l);
                *sizep = asize;
                return ptr;
            }
            ScMremap::ReserveFailure => {
                drop(l);
                *sizep = old_size;
                return 0;
            }
            // Failed to resize...
            ScMremap::Failed => drop(l),
        }
    }

    remap_move(mm, flags, ptr, old_size, sizep)
}

enum ScMremap {
    Success,
    ReserveFailure,
    Failed,
}

/// The in-place supercarrier half of `erts_mremap`, under `mm->mtx`:
/// `supercarrier_resize_success`, `supercarrier_reserve_failure`, or "Failed to resize".
fn supercarrier_mremap(
    mm: &ErtsMemMapper,
    l: &mut ErtsMemMapperGuard,
    in_sa: bool,
    ptr: usize,
    old_size: usize,
    asize: usize,
) -> ScMremap {
    let fixed = mm.fixed();
    if asize == old_size {
        return ScMremap::Success;
    }
    let start = ptr;
    let end = start + old_size;
    let new_end = start + asize;

    if asize < old_size {
        if in_sa && end == l.sa_top {
            l.sa_top = new_end;
            (fixed.unreserve_physical)(ptr + asize, old_size - asize);
            return ScMremap::Success;
        }
        l.size_sc_dec(in_sa, old_size - asize);
        let (_prev, next) = l.map(in_sa).adjacent(start, end);
        let ad_sz = match next {
            Some(next) => {
                let next_end = next.end();
                l.map(in_sa).resize(next, new_end, next_end);
                0
            }
            None => alloc_desc_insert_free_seg(mm, l, in_sa, new_end, end),
        };
        debug_assert!(old_size - asize >= ad_sz);
        let unres_sz = old_size - asize - ad_sz;
        if unres_sz != 0 {
            (fixed.unreserve_physical)(ptr + asize + ad_sz, unres_sz);
        }
        return ScMremap::Success;
    }

    if in_sa && end == l.sa_top {
        if new_end <= l.sua_bot {
            if !(fixed.reserve_physical)(ptr + old_size, asize - old_size) {
                return ScMremap::ReserveFailure;
            }
            l.sa_top = new_end;
            l.size_sc_inc(true, asize - old_size);
            return ScMremap::Success;
        }
    } else {
        let (_prev, next) = l.map(in_sa).adjacent(start, end);
        if let Some(next) = next
            && new_end <= next.end()
        {
            if !(fixed.reserve_physical)(ptr + old_size, asize - old_size) {
                return ScMremap::ReserveFailure;
            }
            if new_end < next.end() {
                let next_end = next.end();
                l.map(in_sa).resize(next, new_end, next_end);
            } else {
                l.delete_and_free(in_sa, next);
            }
            l.size_sc_inc(in_sa, asize - old_size);
            return ScMremap::Success;
        }
    }
    ScMremap::Failed
}

/// `erts_mmap_in_supercarrier`.
pub fn erts_mmap_in_supercarrier(mm: &'static ErtsMemMapper, ptr: usize) -> bool {
    in_supercarrier(mm, ptr)
}

// Port of get_large_page_size, erts/emulator/sys/unix/sys.c, OTP-29.1.1.
fn sys_large_page_size() -> usize {
    #[cfg(target_os = "linux")]
    {
        std::fs::read_to_string("/sys/kernel/mm/transparent_hugepage/hpage_pmd_size")
            .ok()
            .and_then(|value| value.trim().parse().ok())
            .unwrap_or(0)
    }
    #[cfg(not(target_os = "linux"))]
    {
        0
    }
}

/// `erts_exit(1, ...)` of `erts_mmap_init`.
fn mmap_init_exit(msg: &str) -> ! {
    eprintln!("{msg}");
    std::process::exit(1)
}

/// `erts_mmap_init(mm, init)`.
// Port of erts/emulator/sys/common/erl_mmap.c (erts_mmap_init), OTP-29.1.1.
pub(crate) fn erts_mmap_init(mm: &'static ErtsMemMapper, init: &ErtsMMapInit) {
    let page = page_size();
    let mut fixed = ErtsMemMapperFixed::ZERO;
    let mut l = ErtsMemMapperLocked::ZERO;
    let mut start = 0;
    let mut end = 0;
    let mut virtual_map = false;

    if init.scs != 0 {
        let sz = pagealigned_ceiling(init.scs);
        if !init.scrpm {
            start = os_mmap_virtual(0, sz);
            fixed.reserve_physical = os_reserve_physical;
            fixed.unreserve_physical = os_unreserve_physical;
            virtual_map = true;
        } else {
            // The whole supercarrier will by physically reserved all the time.
            let alignment = if init.lp {
                sys_large_page_size().max(ERTS_MMAP_SUPERALIGNED_SIZE)
            } else {
                ERTS_MMAP_SUPERALIGNED_SIZE
            };
            start = os_mmap_aligned(sz, alignment);
        }
        if start == 0 {
            mmap_init_exit(&format!(
                "erts_mmap: Failed to create super carrier of size {} MB",
                init.scs / 1024 / 1024
            ));
        }
        end = start + sz;
        #[cfg(target_os = "linux")]
        if init.lp && !crate::raw::mmap::madvise_hugepage(start, sz) {
            mmap_init_exit(&format!(
                "erts_mmap: Failed to enable THP for the super carrier: {}",
                std::io::Error::last_os_error()
            ));
        }
    }

    if start == 0 {
        fixed.no_os_mmap = false;
        fixed.supercarrier = false;
    } else {
        fixed.no_os_mmap = init.sco;

        let desc_size = init.scrfsd.max(100) * Descriptor::SIZE;
        if desc_size + ERTS_MMAP_SUPERALIGNED_SIZE + page > end - start {
            mmap_init_exit("erts_mmap: No space for segments in super carrier");
        }

        fixed.sa_bot = superaligned_ceiling(start + desc_size);
        l.sa_top = fixed.sa_bot;
        fixed.sua_top = end;
        l.sua_bot = fixed.sua_top;

        l.used.total += fixed.sa_bot - start;

        l.desc.free_list = 0;
        fixed.desc_reserved = 0;

        fixed.size_supercarrier_total = fixed.sua_top - start;

        // Area before (and after) super carrier will be used for free segment descriptors.
        if virtual_map && !os_reserve_physical(start, fixed.sa_bot - start) {
            mmap_init_exit("erts_mmap: Failed to reserve physical memory for descriptors");
        }
        l.desc.unused_start = start;
        l.desc.unused_end = fixed.sa_bot;
        fixed.desc_reserved += (l.desc.unused_end - start) / Descriptor::SIZE;

        // init_free_seg_map(&mm->sa.map, SA_SZ_ADDR_ORDER), (&mm->sua.map,
        // SZ_REVERSE_ADDR_ORDER): `ErtsMemMapperLocked::ZERO` holds both.
        fixed.supercarrier = true;

        l.desc.new_area_hint = end;
    }

    if std::ptr::eq(mm, &raw const *ERTS_LITERAL_MMAPPER) {
        ERTS_LITERALS_START.store(fixed.sa_bot, Relaxed);
        ERTS_LITERALS_SIZE.store(fixed.sua_top - fixed.sa_bot, Relaxed);
    }
    mm.init_fixed(fixed, l);
}

/// `struct erts_mmap_info_struct`.
#[derive(Clone, Copy, Debug, Default)]
pub struct ErtsMmapInfoStruct {
    /// total, total_sa, total_sua, used, used_sa, used_sua.
    pub sizes: [usize; 6],
    /// used, max, allocated, reserved, used_sa, used_sua.
    pub segs: [usize; 6],
    /// `mm->size.os.used`.
    pub os_used: usize,
}

/// The `!hpp` half of `erts_mmap_info`: fill `emis` under `mm->mtx`. The term (and print) half
/// reads `erts_mmap_info_options`, `erts_mmap_supercarrier` and `erts_mmap_no_os_mmap`.
// Port of erts/emulator/sys/common/erl_mmap.c (erts_mmap_info), OTP-29.1.1.
pub fn erts_mmap_info(mm: &'static ErtsMemMapper, emis: &mut ErtsMmapInfoStruct) {
    let fixed = mm.fixed();
    let l = mm.lock();
    emis.sizes[0] = fixed.size_supercarrier_total;
    emis.sizes[1] = l.sa_top - fixed.sa_bot;
    emis.sizes[2] = fixed.sua_top - l.sua_bot;
    emis.sizes[3] = l.used.total;
    emis.sizes[4] = l.used.sa;
    emis.sizes[5] = l.used.sua;

    emis.segs[0] = l.no.free_segs_curr;
    emis.segs[1] = l.no.free_segs_max;
    emis.segs[2] = l.no.free_seg_descs;
    emis.segs[3] = fixed.desc_reserved;
    emis.segs[4] = l.sa_map.nseg;
    emis.segs[5] = l.sua_map.nseg;

    emis.os_used = mm.os_used.load(Relaxed);
    drop(l);
}

/// `mm->supercarrier`.
pub fn erts_mmap_supercarrier(mm: &'static ErtsMemMapper) -> bool {
    mm.fixed().supercarrier
}

/// `mm->no_os_mmap`.
pub fn erts_mmap_no_os_mmap(mm: &'static ErtsMemMapper) -> bool {
    mm.fixed().no_os_mmap
}

/// The values `erts_mmap_info_options` prints and builds; `sco`, `scrpm` and `scrfsd` are
/// reported only when `supercarrier`.
#[derive(Clone, Copy, Debug)]
pub struct ErtsMmapInfoOptions {
    /// `mm->sua.top - mm->sa.bot`.
    pub scs: usize,
    /// `mm->supercarrier`.
    pub supercarrier: bool,
    /// `mm->no_os_mmap`.
    pub sco: bool,
    /// `mm->reserve_physical == reserve_noop`.
    pub scrpm: bool,
    /// `mm->desc.reserved`.
    pub scrfsd: usize,
}

/// `erts_mmap_info_options(mm, ...)`.
// Port of erts/emulator/sys/common/erl_mmap.c (erts_mmap_info_options), OTP-29.1.1.
pub fn erts_mmap_info_options(mm: &'static ErtsMemMapper) -> ErtsMmapInfoOptions {
    let fixed = mm.fixed();
    ErtsMmapInfoOptions {
        scs: fixed.sua_top - fixed.sa_bot,
        supercarrier: fixed.supercarrier,
        sco: fixed.no_os_mmap,
        scrpm: std::ptr::fn_addr_eq(
            fixed.reserve_physical,
            reserve_noop as fn(usize, usize) -> bool,
        ),
        scrfsd: fixed.desc_reserved,
    }
}
