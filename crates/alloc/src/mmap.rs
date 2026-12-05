//! Port of erts/emulator/sys/common/erl_mmap.c, OTP-29.1.1.

use crate::raw::mmap::{
    Descriptor, FreeSegMap, Order, carrier_region, map_descriptor_page, map_virtual, set_physical,
};
use crate::raw::{ERTS_MMAP_SUPERALIGNED_SIZE as ALIGN, MapError, RawRegion, page_size};
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
use std::sync::{Mutex, OnceLock};

/// The immutable options reported by `erts_mmap_info_options`.
#[derive(Clone, Copy, Debug, Default)]
pub struct MmapOptions {
    /// Usable supercarrier reservation size in bytes.
    pub scs: usize,
    /// Options that only exist when the mapper has a supercarrier.
    pub supercarrier: Option<SupercarrierOptions>,
}

/// The options particular to a mapper with a supercarrier.
#[derive(Clone, Copy, Debug)]
pub struct SupercarrierOptions {
    /// Disable allocation outside the supercarrier.
    pub sco: bool,
    /// Physically reserve the entire mapping from initialization.
    pub scrpm: bool,
    /// Number of free segment descriptors reserved at initialization.
    pub scrfsd: usize,
}

/// Snapshot taken under the mapper mutex by `erts_mmap_info`.
#[derive(Clone, Copy, Debug)]
pub struct MmapInfo {
    /// Immutable mapper options.
    pub options: MmapOptions,
    /// Supercarrier size and free-segment descriptor counters, in OTP field order.
    pub supercarrier: Option<SupercarrierInfo>,
    /// Bytes in OS mappings, when allowed.
    pub os_used: Option<usize>,
}

/// Size and descriptor counts for the supercarrier, in OTP field order.
#[derive(Clone, Copy, Debug)]
pub struct SupercarrierInfo {
    /// Total reservation, each area's span, and the total and per-area usage.
    pub sizes: [usize; 6],
    /// Current, peak, allocated and reserved descriptors, then each area's free segments.
    pub free_segs: [usize; 6],
}

struct MmapInit {
    scs: usize,
    sco: bool,
    scrpm: bool,
    scrfsd: usize,
    lp: bool,
}

const DEFAULT_INIT: MmapInit = MmapInit {
    scs: 0,
    sco: true,
    scrpm: true,
    scrfsd: 1 << 16,
    lp: false,
};
const LITERAL_INIT: MmapInit = MmapInit {
    scs: 1024 * 1024 * 1024,
    sco: true,
    scrpm: false,
    scrfsd: 1 << 10,
    lp: false,
};

/// The state of one of OTP's `ErtsMemMapper` instances.
pub struct MemMapper {
    supercarrier: OnceLock<Supercarrier>,
    os_used: AtomicUsize,
}

static DEFAULT_MAPPER: MemMapper = MemMapper::new();
static LITERAL_MAPPER: MemMapper = MemMapper::new();
// Port of erts/emulator/sys/common/erl_mmap.c:408 (`erts_literals_start`, `erts_literals_size`),
// OTP-29.1.1.
static ERTS_LITERALS_START: AtomicUsize = AtomicUsize::new(0);
static ERTS_LITERALS_SIZE: AtomicUsize = AtomicUsize::new(0);

/// `erts_dflt_mmapper`, shared by the mseg allocator instances.
pub fn default_mapper() -> &'static MemMapper {
    &DEFAULT_MAPPER
}

/// `erts_literal_mmapper`, used only by `literal_alloc`.
pub fn literal_mapper() -> &'static MemMapper {
    &LITERAL_MAPPER
}

/// `(erts_literals_start, erts_literals_size)` for `erts_is_in_literal_range` without touching
/// the mapper's `OnceLock`.
// Port of erts/emulator/beam/erl_alloc.h:346-348 (`erts_is_in_literal_range`), OTP-29.1.1.
#[inline(always)]
pub fn literals_range() -> (usize, usize) {
    (
        ERTS_LITERALS_START.load(Relaxed),
        ERTS_LITERALS_SIZE.load(Relaxed),
    )
}

// Port of erl_alloc.c (handle_args) and erl_mseg.c (erts_mseg_init), OTP-29.1.1.
pub(crate) fn erts_mmap_init(flags: &[(&str, Option<&str>)]) {
    let mut default = DEFAULT_INIT;
    let mut literal = LITERAL_INIT;
    for &(option, value) in flags {
        let Some(value) = value else { continue };
        match option {
            "+MMscs" => default.scs = megabytes(value),
            "+MIscs" => literal.scs = megabytes(value),
            "+MMsco" => default.sco = value == "true",
            "+MMscrpm" => default.scrpm = value == "true",
            "+MMscrfsd" => default.scrfsd = parse_amount(value),
            "+MMlp" => {
                default.lp = value == "on";
                literal.lp = default.lp;
            }
            _ => {}
        }
    }
    for (mapper, init) in [(default_mapper(), default), (literal_mapper(), literal)] {
        if init.scs != 0 {
            let supercarrier = Supercarrier::init(init).expect("failed to create supercarrier");
            let (start, size) = (supercarrier.start, supercarrier.end - supercarrier.start);
            assert!(mapper.supercarrier.set(supercarrier).is_ok());
            if std::ptr::eq(mapper, literal_mapper()) {
                ERTS_LITERALS_START.store(start, Relaxed);
                ERTS_LITERALS_SIZE.store(size, Relaxed);
            }
        }
    }
}

fn parse_amount(value: &str) -> usize {
    let value = value.trim_start().trim_start_matches(['+', '-']);
    value
        .split(|c: char| !c.is_ascii_digit())
        .next()
        .expect("numeric prefix")
        .parse()
        .expect("validated allocator option")
}

// Port of get_mb_value, erl_alloc.c, OTP-29.1.1.
fn megabytes(value: &str) -> usize {
    const MB: usize = 1024 * 1024;
    let amount = parse_amount(value);
    if amount == usize::MAX / MB + 1 {
        usize::MAX
    } else {
        amount
            .checked_mul(MB)
            .expect("supercarrier size exceeds address space")
    }
}

// Port of get_large_page_size, erts/emulator/sys/unix/sys.c, OTP-29.1.1.
fn large_page_size() -> usize {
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

// Port of ErtsMemMapper, erl_mmap.c. Only the bounds that move and the descriptor structures
// are inside the lock. The reservation bounds and initialization options are immutable.
struct Supercarrier {
    reservation: RawRegion,
    options: SupercarrierOptions,
    start: usize,
    end: usize,
    total: usize,
    state: Mutex<SupercarrierState>,
}

struct Area {
    top: usize,
    bot: usize,
    map: FreeSegMap,
    used: usize,
}

struct Descriptors {
    free_list: usize,
    unused_start: usize,
    unused_end: usize,
    new_area_hint: usize,
    allocated: usize,
    current: usize,
    max: usize,
}

struct SupercarrierState {
    sa: Area,
    sua: Area,
    desc: Descriptors,
    used: usize,
}

impl Descriptors {
    // Port of add_free_desc_area, erl_mmap.c.
    fn add_area(&mut self, start: usize, end: usize) {
        let count = (end - start) / Descriptor::SIZE;
        for index in 0..count {
            let desc = Descriptor::at(start + index * Descriptor::SIZE);
            desc.set_start(self.free_list);
            self.free_list = desc.address();
        }
        self.allocated += count;
    }

    // Port of alloc_desc and add_unused_free_desc_area, erl_mmap.c.
    fn alloc(&mut self) -> Option<Descriptor> {
        if self.free_list == 0 && self.unused_start < self.unused_end {
            let end = self.unused_start + page_size();
            self.add_area(self.unused_start, end);
            self.unused_start = end;
        }
        if self.free_list == 0 {
            return None;
        }
        let desc = Descriptor::at(self.free_list);
        self.free_list = desc.start();
        self.current += 1;
        self.max = self.max.max(self.current);
        Some(desc)
    }

    // Port of free_desc, erl_mmap.c.
    fn free(&mut self, desc: Descriptor) {
        desc.set_start(self.free_list);
        self.free_list = desc.address();
        self.current -= 1;
    }
}

impl Supercarrier {
    // Port of erts_mmap_init, erl_mmap.c, OTP-29.1.1.
    fn init(init: MmapInit) -> Result<Self, MapError> {
        let size = align_up(init.scs, page_size())?;
        let region = if init.scrpm {
            let align = ALIGN.max(page_size());
            RawRegion::map_aligned(
                size,
                if init.lp {
                    align.max(large_page_size())
                } else {
                    align
                },
            )?
        } else {
            map_virtual(size)?
        };
        #[cfg(target_os = "linux")]
        let region = {
            let mut region = region;
            if init.lp {
                region.advise(libc::MADV_HUGEPAGE)?;
            }
            region
        };
        let base = region.as_ptr() as usize;
        let end = base + size;
        let desc_size = init
            .scrfsd
            .max(100)
            .checked_mul(Descriptor::SIZE)
            .ok_or_else(no_space)?;
        if desc_size > size.saturating_sub(ALIGN + page_size()) {
            return Err(no_space());
        }
        let start = align_up(base + desc_size, ALIGN)?;
        let used = start - base;
        if !init.scrpm {
            set_physical(&region, base, used, true)?;
        }
        Ok(Self {
            reservation: region,
            options: SupercarrierOptions {
                sco: init.sco,
                scrpm: init.scrpm,
                scrfsd: used / Descriptor::SIZE,
            },
            start,
            end,
            total: size,
            state: Mutex::new(SupercarrierState {
                sa: Area {
                    bot: start,
                    top: start,
                    map: FreeSegMap::new(Order::SuperalignedSizeAddress),
                    used: 0,
                },
                sua: Area {
                    bot: end,
                    top: end,
                    map: FreeSegMap::new(Order::SizeReverseAddress),
                    used: 0,
                },
                desc: Descriptors {
                    free_list: 0,
                    unused_start: base,
                    unused_end: start,
                    new_area_hint: end,
                    allocated: 0,
                    current: 0,
                    max: 0,
                },
                used,
            }),
        })
    }

    fn contains(&self, start: usize) -> bool {
        self.start <= start && start < self.end
    }

    fn reserve(&self, start: usize, end: usize) -> Result<(), MapError> {
        if !self.options.scrpm {
            set_physical(&self.reservation, start, end - start, true)?;
        }
        Ok(())
    }

    fn unreserve(&self, start: usize, end: usize) {
        if start != end && !self.options.scrpm {
            set_physical(&self.reservation, start, end - start, false)
                .expect("failed to unreserve memory");
        }
    }

    // Port of alloc_desc_insert_free_seg, erl_mmap.c, OTP-29.1.1.
    fn insert_free(
        &self,
        state: &mut SupercarrierState,
        sa: bool,
        start: usize,
        end: usize,
        os_used: &AtomicUsize,
    ) -> usize {
        if let Some(desc) = state.desc.alloc() {
            state.area(sa).map.insert(desc, start, end);
            return 0;
        }
        let page = page_size();
        if !self.options.sco
            && let Ok(region) = map_descriptor_page(state.desc.new_area_hint)
        {
            let (address, len) = region.into_raw_parts();
            state.desc.new_area_hint = address + len;
            os_used.fetch_add(len, Relaxed);
            state.desc.add_area(address, address + len);
            let desc = state.desc.alloc().expect("new descriptor page");
            state.area(sa).map.insert(desc, start, end);
            return 0;
        }

        let descriptor_area = state
            .sua
            .map
            .lookup(page)
            .map(|desc| (false, desc))
            .or_else(|| state.sa.map.lookup(page).map(|desc| (true, desc)));
        if let Some((desc_sa, desc)) = descriptor_area {
            let desc_start = desc.start();
            let desc_end = desc_start + page;
            if self.reserve(desc_start, desc_end).is_ok() {
                state.used += page;
                state.area(desc_sa).used += page;
                state.desc.add_area(desc_start, desc_end);
                state.consume_free(desc_sa, desc, desc_end);
                let desc = state.desc.alloc().expect("new descriptor page");
                state.area(sa).map.insert(desc, start, end);
                return 0;
            }
        }
        let desc_end = start + page;
        state.desc.add_area(start, desc_end);
        if desc_end != end {
            let desc = state.desc.alloc().expect("new descriptor page");
            state.area(sa).map.insert(desc, desc_end, end);
        }
        page
    }

    // Port of the supercarrier branch of erts_mmap, erl_mmap.c, OTP-29.1.1.
    fn map(
        &self,
        size: usize,
        superaligned: bool,
        os_used: &AtomicUsize,
    ) -> Result<Option<RawRegion>, MapError> {
        let mut state = self.state.lock().expect("mmap mutex");
        if !superaligned {
            if let Some(desc) = state.sua.map.lookup(size) {
                let start = desc.start();
                let end = start + size;
                self.reserve(start, end)?;
                state.consume_free(false, desc, end);
                return Ok(Some(state.mapped(false, start, size)));
            }
            if size <= state.sua.bot - state.sa.top {
                let start = state.sua.bot - size;
                self.reserve(start, state.sua.bot)?;
                state.sua.bot = start;
                return Ok(Some(state.mapped(false, start, size)));
            }
        }

        let size = align_up(size, ALIGN)?;
        if let Some(desc) = state.sa.map.lookup(size) {
            let start = desc.start();
            let segment = align_up(start, ALIGN)?;
            let end = segment + size;
            self.reserve(start, end)?;
            let region = state.mapped(true, segment, size);
            if desc.end() == end && start != segment {
                state.sa.map.resize(desc, start, segment);
            } else {
                state.consume_free(true, desc, end);
                if start != segment {
                    let used = self.insert_free(&mut state, false, start, segment, os_used);
                    self.unreserve(start + used, segment);
                }
            }
            return Ok(Some(region));
        }
        if superaligned {
            let start = state.sa.top;
            let segment = align_up(start, ALIGN)?;
            let end = segment.checked_add(size).ok_or_else(no_space)?;
            if end <= state.sua.bot {
                self.reserve(start, end)?;
                state.sa.top = end;
                let region = state.mapped(true, segment, size);
                if start != segment {
                    let used = self.insert_free(&mut state, false, start, segment, os_used);
                    self.unreserve(start + used, segment);
                }
                return Ok(Some(region));
            }
            if let Some(desc) = state
                .sua
                .map
                .lookup(size.checked_add(ALIGN).ok_or_else(no_space)?)
            {
                let start = desc.start();
                let original_end = desc.end();
                let segment = align_up(start, ALIGN)?;
                let end = segment + size;
                self.reserve(segment, original_end)?;
                let region = state.mapped(false, segment, size);
                if start != segment {
                    state.sua.map.resize(desc, start, segment);
                }
                if end != original_end {
                    let used = if start == segment {
                        state.sua.map.resize(desc, end, original_end);
                        0
                    } else {
                        self.insert_free(&mut state, false, end, original_end, os_used)
                    };
                    self.unreserve(end + used, original_end);
                }
                return Ok(Some(region));
            }
        }
        Ok(None)
    }

    // Port of the supercarrier branch of erts_munmap, erl_mmap.c, OTP-29.1.1.
    fn unmap(&self, start: usize, size: usize, os_used: &AtomicUsize) {
        let mut state = self.state.lock().expect("mmap mutex");
        let end = start + size;
        let sa = start < state.sa.top;
        let (prev, next) = state.area(sa).map.adjacent(start, end);
        state.used -= size;
        state.area(sa).used -= size;

        let used = if sa && end == state.sa.top {
            state.sa.top = prev.map_or(start, Descriptor::start);
            if let Some(prev) = prev {
                state.remove_free(true, prev);
            }
            0
        } else if !sa && start == state.sua.bot {
            state.sua.bot = next.map_or(end, Descriptor::end);
            if let Some(next) = next {
                state.remove_free(false, next);
            }
            0
        } else {
            let free_start = prev.map_or(start, Descriptor::start);
            let free_end = next.map_or(end, Descriptor::end);
            if let Some(prev) = prev {
                if let Some(next) = next {
                    state.remove_free(sa, next);
                }
                state.area(sa).map.resize(prev, free_start, free_end);
                0
            } else if let Some(next) = next {
                state.area(sa).map.resize(next, free_start, free_end);
                0
            } else {
                self.insert_free(&mut state, sa, start, end, os_used)
            }
        };
        self.unreserve(start + used, end);
    }

    // Port of the in-place supercarrier branch of erts_mremap, erl_mmap.c, OTP-29.1.1.
    fn resize(
        &self,
        state: &mut SupercarrierState,
        address: usize,
        old: usize,
        new: usize,
        os_used: &AtomicUsize,
    ) -> Result<bool, MapError> {
        let sa = address < state.sa.top;
        if new == old {
            return Ok(true);
        }
        let end = address + old;
        let new_end = address.checked_add(new).ok_or_else(no_space)?;
        if new < old {
            if sa && end == state.sa.top {
                state.sa.top = new_end;
                self.unreserve(new_end, end);
                return Ok(true);
            }
            state.used -= old - new;
            state.area(sa).used -= old - new;
            let (_, next) = state.area(sa).map.adjacent(address, end);
            let used = if let Some(next) = next {
                state.area(sa).map.resize(next, new_end, next.end());
                0
            } else {
                self.insert_free(state, sa, new_end, end, os_used)
            };
            self.unreserve(new_end + used, end);
            return Ok(true);
        }
        if sa && end == state.sa.top {
            if new_end > state.sua.bot {
                return Ok(false);
            }
            self.reserve(end, new_end)?;
            state.sa.top = new_end;
        } else {
            let (_, next) = state.area(sa).map.adjacent(address, end);
            let Some(next) = next.filter(|next| new_end <= next.end()) else {
                return Ok(false);
            };
            self.reserve(end, new_end)?;
            state.consume_free(sa, next, new_end);
        }
        state.used += new - old;
        state.area(sa).used += new - old;
        Ok(true)
    }
}

impl SupercarrierState {
    fn area(&mut self, sa: bool) -> &mut Area {
        if sa { &mut self.sa } else { &mut self.sua }
    }

    fn remove_free(&mut self, sa: bool, desc: Descriptor) {
        self.area(sa).map.delete(desc);
        self.desc.free(desc);
    }

    fn consume_free(&mut self, sa: bool, desc: Descriptor, used_end: usize) {
        if used_end == desc.end() {
            self.remove_free(sa, desc);
        } else {
            self.area(sa).map.resize(desc, used_end, desc.end());
        }
    }

    fn mapped(&mut self, sa: bool, start: usize, size: usize) -> RawRegion {
        self.used += size;
        self.area(sa).used += size;
        carrier_region(start, size)
    }
}

fn align_up(size: usize, align: usize) -> Result<usize, MapError> {
    size.checked_next_multiple_of(align).ok_or_else(no_space)
}

fn no_space() -> MapError {
    MapError(std::io::Error::from_raw_os_error(libc::ENOMEM))
}

impl MemMapper {
    const fn new() -> Self {
        Self {
            supercarrier: OnceLock::new(),
            os_used: AtomicUsize::new(0),
        }
    }

    /// Returns the address range reserved for the supercarrier's segments.
    pub fn range(&self) -> (usize, usize) {
        self.supercarrier
            .get()
            .map_or((0, 0), |sc| (sc.start, sc.end))
    }

    /// Reads the initialization options of the mapper.
    // Port of erts_mmap_info_options, erl_mmap.c, OTP-29.1.1.
    pub fn info_options(&self) -> MmapOptions {
        self.supercarrier
            .get()
            .map_or(MmapOptions::default(), |sc| MmapOptions {
                scs: sc.end - sc.start,
                supercarrier: Some(sc.options),
            })
    }

    /// Captures the live state of the mapper for an allocator-info reply.
    // Port of erts_mmap_info, erl_mmap.c, OTP-29.1.1.
    pub fn info(&self) -> MmapInfo {
        let options = self.info_options();
        let (supercarrier, os_used) = if let Some(sc) = self.supercarrier.get() {
            let state = sc.state.lock().expect("mmap mutex");
            let sa = &state.sa;
            let sua = &state.sua;
            let desc = &state.desc;
            let info = SupercarrierInfo {
                sizes: [
                    sc.total,
                    sa.top - sa.bot,
                    sua.top - sua.bot,
                    state.used,
                    sa.used,
                    sua.used,
                ],
                free_segs: [
                    desc.current,
                    desc.max,
                    desc.allocated,
                    sc.options.scrfsd,
                    sa.map.nseg,
                    sua.map.nseg,
                ],
            };
            (
                Some(info),
                (!sc.options.sco).then(|| self.os_used.load(Relaxed)),
            )
        } else {
            (None, Some(self.os_used.load(Relaxed)))
        };
        MmapInfo {
            options,
            supercarrier,
            os_used,
        }
    }

    // Port of erts_mmap, erl_mmap.c, OTP-29.1.1.
    pub(crate) fn map(
        &self,
        size: usize,
        superaligned: bool,
        supercarrier_only: bool,
    ) -> Result<RawRegion, MapError> {
        let size = align_up(size.max(1), page_size())?;
        if let Some(sc) = self.supercarrier.get() {
            if let Some(region) = sc.map(size, superaligned, &self.os_used)? {
                return Ok(region);
            }
            if sc.options.sco {
                return Err(no_space());
            }
        }
        if supercarrier_only {
            return Err(no_space());
        }
        let region = if superaligned {
            RawRegion::map_aligned(align_up(size, ALIGN)?, ALIGN.max(page_size()))?
        } else {
            RawRegion::map(size)?
        };
        self.os_used.fetch_add(region.len(), Relaxed);
        Ok(region)
    }

    // Port of erts_munmap, erl_mmap.c, OTP-29.1.1.
    pub(crate) fn unmap(&self, region: RawRegion) {
        let address = region.as_ptr() as usize;
        if let Some(sc) = self.supercarrier.get().filter(|sc| sc.contains(address)) {
            let (address, size) = region.into_raw_parts();
            sc.unmap(address, size, &self.os_used);
        } else {
            self.os_used.fetch_sub(region.len(), Relaxed);
            drop(region);
        }
    }

    // Port of erts_mremap and remap_move, erl_mmap.c, OTP-29.1.1.
    pub(crate) fn resize(
        &self,
        region: &mut RawRegion,
        size: usize,
        superaligned: bool,
    ) -> Result<(), MapError> {
        let address = region.as_ptr() as usize;
        let alignment = if superaligned {
            ALIGN.max(page_size())
        } else {
            page_size()
        };
        let size = align_up(size, alignment)?;
        let old = region.len();
        if let Some(sc) = self.supercarrier.get() {
            if sc.contains(address) {
                let mut state = sc.state.lock().expect("mmap mutex");
                let sa = address < state.sa.top;
                if sa != superaligned && state.area(superaligned).map.lookup(size).is_some() {
                    drop(state);
                    return self.remap_move(region, size, superaligned, true);
                }
                let resized = sc.resize(&mut state, address, old, size, &self.os_used)?;
                drop(state);
                if resized {
                    let prior = std::mem::replace(region, carrier_region(address, size));
                    prior.into_raw_parts();
                    return Ok(());
                }
                return self.remap_move(region, size, superaligned, false);
            }
            if let Ok(()) = self.remap_move(region, size, superaligned, true) {
                return Ok(());
            }
        }
        if (size <= old && address.is_multiple_of(alignment))
            || (cfg!(target_os = "linux") && !superaligned)
        {
            region.resize_preserving(size, alignment)?;
            if size > old {
                self.os_used.fetch_add(size - old, Relaxed);
            } else {
                self.os_used.fetch_sub(old - size, Relaxed);
            }
            Ok(())
        } else {
            self.remap_move(region, size, superaligned, false)
        }
    }

    fn remap_move(
        &self,
        region: &mut RawRegion,
        size: usize,
        superaligned: bool,
        supercarrier_only: bool,
    ) -> Result<(), MapError> {
        let mut replacement = self.map(size, superaligned, supercarrier_only)?;
        let len = region.len().min(replacement.len());
        replacement.bytes_mut().expect("writable segment")[..len]
            .copy_from_slice(&region.bytes().expect("readable segment")[..len]);
        self.unmap(std::mem::replace(region, replacement));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use similar_asserts::assert_eq;

    #[test]
    fn mmap_os_usage_tracks_mapping_resize_and_release() {
        let mapper = MemMapper::new();
        let page = page_size();
        let mut region = mapper.map(page * 2, false, false).unwrap();
        assert_eq!(mapper.info().os_used, Some(page * 2));
        mapper.resize(&mut region, page, false).unwrap();
        assert_eq!(mapper.info().os_used, Some(page));
        mapper.unmap(region);
        assert_eq!(mapper.info().os_used, Some(0));
    }

    #[test]
    fn mmap_supercarrier_reuses_and_coalesces_free_segments() {
        let mapper = MemMapper::new();
        let supercarrier = Supercarrier::init(MmapInit {
            scs: 8 * 1024 * 1024,
            ..LITERAL_INIT
        })
        .unwrap();
        assert!(mapper.supercarrier.set(supercarrier).is_ok());
        let unit = ALIGN.max(page_size());
        for superaligned in [true, false] {
            let mut segments: Vec<_> = (0..16)
                .map(|index| {
                    mapper
                        .map(unit * (index % 3 + 1), superaligned, true)
                        .unwrap()
                })
                .map(Some)
                .collect();
            let first_address = segments[1].as_ref().unwrap().as_ptr();
            for index in [1, 3, 5, 7, 9, 11, 13] {
                mapper.unmap(segments[index].take().unwrap());
            }
            let info = mapper.info().supercarrier.unwrap();
            assert_eq!(info.free_segs[0], 7);
            assert_eq!(info.free_segs[if superaligned { 4 } else { 5 }], 7);
            let reused = mapper.map(unit * 2, superaligned, true).unwrap();
            if superaligned {
                assert_eq!(reused.as_ptr(), first_address);
            }
            mapper.unmap(reused);
            for region in segments.into_iter().flatten() {
                mapper.unmap(region);
            }
            let info = mapper.info().supercarrier.unwrap();
            assert_eq!(info.sizes[1], 0);
            assert_eq!(info.sizes[2], 0);
            assert_eq!(info.sizes[4], 0);
            assert_eq!(info.sizes[5], 0);
            assert_eq!(info.free_segs[0], 0);
            assert_eq!(info.free_segs[1], 7);
        }
    }
}
