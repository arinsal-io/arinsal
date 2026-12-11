//! x86_64 executable memory backed by the ERTS dual-mapped JIT allocator path.
//!
//! Port of `erts/emulator/beam/jit/beam_jit_main.cpp:181-229` and asmjit's
//! `JitAllocator::alloc/release` plus `VirtMem::alloc_dual_mapping`, OTP-29.1.1.

use core::fmt;
#[cfg(target_os = "linux")]
use rustix::fd::OwnedFd;
#[cfg(target_os = "linux")]
use rustix::fs::{MemfdFlags, Mode, OFlags, ftruncate, memfd_create, open};
#[cfg(target_os = "linux")]
use rustix::io::Errno;
#[cfg(target_os = "linux")]
use rustix::{shm, system};
#[cfg(target_os = "linux")]
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};

#[allow(unsafe_code)]
mod raw;
use raw::allocator;
pub use raw::{beamasm_purge_module, write_code};

const GRANULARITY: usize = 64;
const CONFIGURED_BLOCK_SIZE: usize = 32 * 1024 * 1024;
const MAX_BLOCK_SIZE: usize = 64 * 1024 * 1024;
const MAX_REQUEST_SIZE: usize = u32::MAX as usize / 2;
#[cfg(target_os = "linux")]
static MEMFD_UNSUPPORTED: AtomicBool = AtomicBool::new(false);
#[cfg(target_os = "linux")]
static SHM_SEQUENCE: AtomicU64 = AtomicU64::new(0);
#[cfg(target_os = "linux")]
static MEMFD_EXEC_SUPPORTED: AtomicU8 = AtomicU8::new(0);

/// Failures from the executable-memory allocator.
#[derive(Debug)]
pub enum ExecError {
    /// A zero or overflowing allocation size was requested.
    InvalidSize,
    /// The request exceeds asmjit's supported span size.
    RequestTooLarge,
    /// A virtual-memory operation failed.
    MappingFailed(std::io::Error),
    /// A dual mapping could not be protected on macOS.
    ProtectionFailed(i32),
    /// The allocator could not reserve a span.
    OutOfMemory,
    /// A write exceeds this executable span.
    OutOfBounds {
        offset: usize,
        len: usize,
        capacity: usize,
    },
    /// The allocator did not find the RX address being released.
    InvalidSpan,
    /// Single-mapped RWX memory was explicitly requested (`+JMsingle`/`+JPperf`) and failed.
    SingleMappingFailed,
    /// This target has no implementation of asmjit's dual mapping path.
    UnsupportedTarget,
}

impl fmt::Display for ExecError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidSize => f.write_str("executable memory size must be nonzero"),
            Self::RequestTooLarge => f.write_str("executable memory request is too large"),
            Self::MappingFailed(error) => write!(f, "executable memory mapping failed: {error}"),
            Self::ProtectionFailed(code) => {
                write!(f, "dual mapping protection failed with Mach error {code}")
            }
            Self::OutOfMemory => f.write_str("executable memory allocator is out of memory"),
            Self::OutOfBounds {
                offset,
                len,
                capacity,
            } => write!(
                f,
                "range [{offset}..{}) exceeds executable span capacity {capacity}",
                offset.saturating_add(*len)
            ),
            Self::InvalidSpan => f.write_str("executable span is not allocated"),
            Self::SingleMappingFailed => f.write_str(
                "jit: Failed to allocate executable+writable memory. Either allow this or disable both the '+JPperf' and '+JMsingle' options.",
            ),
            Self::UnsupportedTarget => {
                f.write_str("dual-mapped executable memory is unsupported on this target")
            }
        }
    }
}
impl std::error::Error for ExecError {}

/// One read/execute alias and one read/write alias for the same backing span.
struct DualMapping {
    rx: *mut u8,
    rw: *mut u8,
    size: usize,
}

impl DualMapping {
    // Port of asmjit `VirtMem::alloc_dual_mapping` and `VirtMem::alloc` in
    // erts/emulator/asmjit/core/virtmem.cpp, selected by beam_jit_main.cpp:pick_allocator.
    fn new(size: usize, single_mapped: bool) -> Result<Self, ExecError> {
        #[cfg(target_os = "linux")]
        {
            if single_mapped {
                raw::linux_single_mapping(size)
            } else {
                raw::linux_dual_mapping(size)
            }
        }
        #[cfg(all(target_os = "macos", target_arch = "x86_64"))]
        {
            if single_mapped {
                raw::macos_x86_single_mapping(size)
            } else {
                raw::macos_x86_dual_mapping(size)
            }
        }
        #[cfg(not(any(target_os = "linux", all(target_os = "macos", target_arch = "x86_64"))))]
        {
            let _ = (size, single_mapped);
            Err(ExecError::UnsupportedTarget)
        }
    }
}

struct AllocatorBlock {
    mapping: DualMapping,
    area_count: u32,
    used_count: u32,
    largest_free: u32,
    search_start: u32,
    search_end: u32,
    incremental: bool,
    dirty: bool,
    empty: bool,
    used: Vec<u64>,
    stop: Vec<u64>,
}

impl AllocatorBlock {
    // Port of erts/emulator/asmjit/core/jitallocator.cpp:340-379 (clear_block/mark_allocated_area).
    fn new(size: usize, single_mapped: bool) -> Result<Self, ExecError> {
        let mapping = DualMapping::new(size, single_mapped)?;
        let area_count =
            u32::try_from(size / GRANULARITY).map_err(|_| ExecError::RequestTooLarge)?;
        let word_count = (area_count as usize).div_ceil(u64::BITS as usize);
        let mut used = Vec::new();
        let mut stop = Vec::new();
        used.try_reserve_exact(word_count)
            .map_err(|_| ExecError::OutOfMemory)?;
        stop.try_reserve_exact(word_count)
            .map_err(|_| ExecError::OutOfMemory)?;
        used.resize(word_count, 0);
        stop.resize(word_count, 0);
        used[0] = 1;
        stop[0] = 1;
        Ok(Self {
            mapping,
            area_count,
            used_count: 1,
            largest_free: area_count - 1,
            search_start: 1,
            search_end: area_count,
            incremental: true,
            dirty: false,
            empty: true,
            used,
            stop,
        })
    }

    fn is_used(&self, area: u32) -> bool {
        self.used[area as usize / 64] & (1_u64 << (area % 64)) != 0
    }

    fn set_bit(bits: &mut [u64], area: u32, value: bool) {
        let word = &mut bits[area as usize / 64];
        let mask = 1_u64 << (area % 64);
        if value {
            *word |= mask;
        } else {
            *word &= !mask;
        }
    }

    fn find_free_range(&mut self, needed: u32) -> Option<u32> {
        let mut run_start = None;
        let mut run_len = 0_u32;
        let mut first_free = None;
        let mut last_free_end = self.search_start;
        let mut largest = 0_u32;
        for area in self.search_start..self.search_end {
            if !self.is_used(area) {
                let start = *run_start.get_or_insert(area);
                if first_free.is_none() {
                    first_free = Some(start);
                }
                run_len += 1;
                last_free_end = area + 1;
                largest = largest.max(run_len);
                if run_len >= needed {
                    return Some(start);
                }
            } else {
                run_start = None;
                run_len = 0;
            }
        }
        if let Some(start) = first_free {
            self.search_start = start;
            self.search_end = last_free_end;
            self.largest_free = largest;
        } else {
            self.largest_free = 0;
        }
        self.dirty = false;
        None
    }

    fn allocate(&mut self, count: u32) -> Option<u32> {
        let area = if self.incremental && self.largest_free >= count {
            self.largest_free -= count;
            self.search_start
        } else if self.area_count - self.used_count >= count
            && (self.dirty || self.largest_free >= count)
        {
            self.find_free_range(count)?
        } else {
            return None;
        };
        self.mark_allocated(area, area + count);
        Some(area)
    }

    fn mark_allocated(&mut self, start: u32, end: u32) {
        for area in start..end {
            Self::set_bit(&mut self.used, area, true);
        }
        Self::set_bit(&mut self.stop, end - 1, true);
        self.used_count += end - start;
        if self.area_count == self.used_count {
            self.search_start = self.area_count;
            self.search_end = 0;
            self.largest_free = 0;
            self.dirty = false;
        } else {
            if self.search_start == start {
                self.search_start = end;
            }
            if self.search_end == end {
                self.search_end = start;
            }
            self.dirty = true;
        }
        self.empty = false;
    }

    /// The number of areas of the span allocated at `start`: up to its stop bit.
    fn span_areas(&self, start: u32) -> Option<u32> {
        if start == 0 || start >= self.area_count || !self.is_used(start) {
            return None;
        }
        let end_bit = (start..self.area_count)
            .find(|area| self.stop[*area as usize / 64] & (1_u64 << (*area % 64)) != 0)?;
        Some(end_bit + 1 - start)
    }

    // Port of asmjit `JitAllocatorBlock::mark_released_area`, jitallocator.cpp:383-415.
    fn release(&mut self, start: u32) -> Result<(), ExecError> {
        if start == 0 || start >= self.area_count || !self.is_used(start) {
            return Err(ExecError::InvalidSpan);
        }
        let end_bit = (start..self.area_count)
            .find(|area| self.stop[*area as usize / 64] & (1_u64 << (*area % 64)) != 0)
            .ok_or(ExecError::InvalidSpan)?;
        let end = end_bit + 1;
        let count = end - start;
        for area in start..end {
            Self::set_bit(&mut self.used, area, false);
        }
        Self::set_bit(&mut self.stop, end_bit, false);
        self.used_count -= count;
        if self.incremental && self.search_start == end {
            self.search_start -= count;
            self.largest_free += count;
        } else {
            self.search_start = self.search_start.min(start);
            self.search_end = self.search_end.max(end);
            self.dirty = self.used_count != 1;
            self.incremental = false;
            if self.used_count == 1 {
                self.search_start = 1;
                self.search_end = self.area_count;
                self.largest_free = self.area_count - 1;
                self.empty = true;
            }
        }
        Ok(())
    }
}

struct JitAllocator {
    blocks: Vec<AllocatorBlock>,
    single_mapped: bool,
}

// Port of erts/emulator/asmjit/core/jitallocator.h (JitAllocator::Span), OTP-29.1.1.
struct Span {
    rx: *mut u8,
    rw: *mut u8,
    size: usize,
}

impl JitAllocator {
    // Port of `beam_jit_main.cpp:create_allocator`: probe alloc(1), report whether the
    // mapping is single-mapped (`rx == rw`), then release its RX span.
    fn probe(&mut self) -> Result<bool, ExecError> {
        let span = self.allocate(1)?;
        let single_mapped = span.rx == span.rw;
        let _ = self.release(span.rx);
        Ok(single_mapped)
    }

    // Port of erts/emulator/asmjit/core/jitallocator.cpp:888-1000 for ERTS's default single
    // pool, 64-byte granularity, initial padding, and 32 MiB configured block size.
    fn allocate(&mut self, requested: usize) -> Result<Span, ExecError> {
        if requested == 0 {
            return Err(ExecError::InvalidSize);
        }
        let size = requested
            .checked_add(GRANULARITY - 1)
            .ok_or(ExecError::InvalidSize)?
            & !(GRANULARITY - 1);
        if size > MAX_REQUEST_SIZE {
            return Err(ExecError::RequestTooLarge);
        }
        let count = u32::try_from(size / GRANULARITY).map_err(|_| ExecError::RequestTooLarge)?;
        let span_at = |block: &AllocatorBlock, area: u32| {
            let offset = area as usize * GRANULARITY;
            Span {
                rx: block.mapping.rx.wrapping_add(offset),
                rw: block.mapping.rw.wrapping_add(offset),
                size,
            }
        };
        for block in &mut self.blocks {
            if let Some(area) = block.allocate(count) {
                return Ok(span_at(block, area));
            }
        }

        let block_size = self.ideal_block_size(size)?;
        let mut block = AllocatorBlock::new(block_size, self.single_mapped)?;
        let area = block.allocate(count).ok_or(ExecError::OutOfMemory)?;
        let span = span_at(&block, area);
        self.blocks
            .try_reserve(1)
            .map_err(|_| ExecError::OutOfMemory)?;
        self.blocks.push(block);
        Ok(span)
    }

    fn ideal_block_size(&self, allocation_size: usize) -> Result<usize, ExecError> {
        let mut block_size = self
            .blocks
            .last()
            .map_or(CONFIGURED_BLOCK_SIZE, |block| block.mapping.size);
        let allocation_size = allocation_size
            .checked_add(GRANULARITY)
            .ok_or(ExecError::InvalidSize)?;
        if block_size < MAX_BLOCK_SIZE {
            block_size = block_size.checked_mul(2).ok_or(ExecError::InvalidSize)?;
        }
        if allocation_size > block_size {
            block_size = allocation_size
                .checked_add(CONFIGURED_BLOCK_SIZE - 1)
                .ok_or(ExecError::InvalidSize)?
                & !(CONFIGURED_BLOCK_SIZE - 1);
        }
        Ok(block_size)
    }

    /// `JitAllocator::query(span, rx)`: the writable alias and the size of the span that
    /// starts at `rx`.
    // Port of erts/emulator/asmjit/core/jitallocator.cpp:1128-1160 (JitAllocator::query),
    // OTP-29.1.1.
    fn query(&self, rx: *const u8) -> Result<(*mut u8, usize), ExecError> {
        let block = self
            .blocks
            .iter()
            .find(|block| {
                let start = block.mapping.rx as usize;
                (start..start + block.mapping.size).contains(&(rx as usize))
            })
            .ok_or(ExecError::InvalidSpan)?;
        let offset = rx as usize - block.mapping.rx as usize;
        if !offset.is_multiple_of(GRANULARITY) {
            return Err(ExecError::InvalidSpan);
        }
        let areas = block
            .span_areas((offset / GRANULARITY) as u32)
            .ok_or(ExecError::InvalidSpan)?;
        Ok((
            block.mapping.rw.wrapping_add(offset),
            areas as usize * GRANULARITY,
        ))
    }

    // Port of erts/emulator/asmjit/core/jitallocator.cpp:1009-1045: identify the owner from the RX address and use
    // each span's stop bit as its end sentinel. One empty block remains available for reuse.
    fn release(&mut self, rx: *mut u8) -> Result<(), ExecError> {
        let index = self
            .blocks
            .iter()
            .position(|block| {
                let start = block.mapping.rx as usize;
                (start..start + block.mapping.size).contains(&(rx as usize))
            })
            .ok_or(ExecError::InvalidSpan)?;
        let block_start = self.blocks[index].mapping.rx as usize;
        let offset = (rx as usize)
            .checked_sub(block_start)
            .ok_or(ExecError::InvalidSpan)?;
        if !offset.is_multiple_of(GRANULARITY) {
            return Err(ExecError::InvalidSpan);
        }
        self.blocks[index].release((offset / GRANULARITY) as u32)?;
        if self.blocks[index].empty
            && self
                .blocks
                .iter()
                .enumerate()
                .any(|(other, block)| other != index && block.empty)
        {
            self.blocks.remove(index);
        }
        Ok(())
    }
}

// Port of erts/emulator/beam/jit/beam_jit_main.cpp:155 (create_allocator), OTP-29.1.1.
fn create_allocator(single_mapped: bool) -> Result<(JitAllocator, bool), ExecError> {
    let mut allocator = JitAllocator {
        blocks: Vec::new(),
        single_mapped,
    };
    let actual_single = allocator.probe()?;
    Ok((allocator, actual_single))
}

/// Selects the process-wide JIT allocator mapping mode: dual-mapped W^X by default (falling back
/// to single-mapped RWX if dual mapping is unavailable), or forced single-mapped RWX when
/// `single_map` is true (`+JMsingle true` or `+JPperf`).
// Port of erts/emulator/beam/jit/beam_jit_main.cpp:155-243 (create_allocator, pick_allocator),
// OTP-29.1.1.
pub fn pick_allocator(single_map: bool) -> Result<(), ExecError> {
    let (allocator, actual_single) = if single_map {
        create_allocator(true).map_err(|_| ExecError::SingleMappingFailed)?
    } else {
        create_allocator(false).or_else(|_| create_allocator(true))?
    };
    if single_map && !actual_single {
        return Err(ExecError::SingleMappingFailed);
    }
    raw::init_allocator(allocator);
    Ok(())
}

/// A span allocated from ERTS's process-wide 32 MiB configured JIT allocator.
pub struct CodeMemory {
    rx: *mut u8,
    rw: *mut u8,
    capacity: usize,
}

impl CodeMemory {
    /// Allocates a span with separate writable and executable aliases.
    // Port of `beam_jit_main.cpp:181-229` and asmjit `JitAllocator::alloc`, OTP-29.1.1.
    pub fn new(capacity: usize) -> Result<Self, ExecError> {
        if capacity == 0 {
            return Err(ExecError::InvalidSize);
        }
        let mut allocator = allocator()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Span { rx, rw, size } = allocator.allocate(capacity)?;
        Ok(Self {
            rx,
            rw,
            capacity: size,
        })
    }

    /// Returns the allocator-rounded span capacity.
    pub fn capacity(&self) -> usize {
        self.capacity
    }

    /// Copies bytes through the RW alias; the RX alias remains executable throughout.
    pub fn write(&mut self, offset: usize, bytes: &[u8]) -> Result<(), ExecError> {
        self.writable(offset, bytes.len())?.copy_from_slice(bytes);
        Ok(())
    }

    /// Returns the RX alias address.
    pub fn as_ptr(&self) -> *const u8 {
        self.rx
    }

    /// Gives up the handle: the span stays allocated, owned by its executable address (erts'
    /// `executable_region`), until [`CodeMemory::from_raw`] takes it back. Returns the
    /// executable and the writable address (`writable_region`).
    pub fn into_raw(self) -> (*const u8, *mut u8) {
        let span = core::mem::ManuallyDrop::new(self);
        (span.rx, span.rw)
    }

    /// Returns the RW alias address for identity checks and allocator integrations.
    pub fn as_rw_ptr(&self) -> *const u8 {
        self.rw
    }
}

#[cfg(target_os = "linux")]
// Port of asmjit `AnonymousMemory::open` and `AnonymousMemory::allocate`, virtmem.cpp:588-696.
fn anonymous_fd(size: usize) -> Result<OwnedFd, ExecError> {
    if !MEMFD_UNSUPPORTED.load(Ordering::Relaxed) {
        // AsmJit passes MFD_EXEC on kernels that support it and falls back to shm_open only when
        // the memfd_create syscall itself is unavailable.
        match memfd_create("vmem", MemfdFlags::CLOEXEC | memfd_exec_flag()) {
            Ok(fd) => {
                resize_fd(&fd, size)?;
                return Ok(fd);
            }
            Err(Errno::NOSYS) => MEMFD_UNSUPPORTED.store(true, Ordering::Relaxed),
            Err(error) => return Err(ExecError::MappingFailed(error.into())),
        }
    }
    shm_fd(size)
}

#[cfg(target_os = "linux")]
fn resize_fd(fd: &OwnedFd, size: usize) -> Result<(), ExecError> {
    let size = u64::try_from(size).map_err(|_| ExecError::InvalidSize)?;
    ftruncate(fd, size).map_err(|error| ExecError::MappingFailed(error.into()))
}

#[cfg(target_os = "linux")]
fn shm_fd(size: usize) -> Result<OwnedFd, ExecError> {
    let prefer_tmp = raw::shm_prefers_tmp()?;
    for _ in 0..100 {
        let (fd, name, is_tmp) = match open_anonymous_file(prefer_tmp) {
            Ok(opened) => opened,
            Err(ExecError::MappingFailed(error))
                if error.raw_os_error() == Some(Errno::EXIST.raw_os_error()) =>
            {
                continue;
            }
            Err(error) => return Err(error),
        };
        if is_tmp {
            let _ = rustix::fs::unlink(name.as_str());
        } else {
            let _ = shm::unlink(name.as_str());
        }
        resize_fd(&fd, size)?;
        return Ok(fd);
    }
    Err(ExecError::MappingFailed(Errno::EXIST.into()))
}

#[cfg(target_os = "linux")]
// Port of asmjit `get_mfd_exec_flag`, virtmem.cpp:525-543.
fn memfd_exec_flag() -> MemfdFlags {
    match MEMFD_EXEC_SUPPORTED.load(Ordering::Relaxed) {
        1 => return MemfdFlags::empty(),
        2 => return MemfdFlags::EXEC,
        _ => {}
    }
    let info = system::uname();
    let release = info.release().to_bytes();
    let mut parts = release.split(|byte| *byte == b'.');
    let major = parts.next().and_then(parse_decimal).unwrap_or_default();
    let minor = parts.next().and_then(parse_decimal).unwrap_or_default();
    let flag = if major > 6 || (major == 6 && minor >= 3) {
        MemfdFlags::EXEC
    } else {
        MemfdFlags::empty()
    };
    MEMFD_EXEC_SUPPORTED.store(if flag.is_empty() { 1 } else { 2 }, Ordering::Relaxed);
    flag
}

#[cfg(target_os = "linux")]
fn parse_decimal(bytes: &[u8]) -> Option<u32> {
    let end = bytes
        .iter()
        .position(|byte| !byte.is_ascii_digit())
        .unwrap_or(bytes.len());
    std::str::from_utf8(&bytes[..end]).ok()?.parse().ok()
}

#[cfg(target_os = "linux")]
// Port of asmjit `AnonymousMemory::open`, virtmem.cpp:588-675.
fn open_anonymous_file(prefer_tmp: bool) -> Result<(OwnedFd, String, bool), ExecError> {
    let sequence = SHM_SEQUENCE.fetch_add(1, Ordering::Relaxed);
    if prefer_tmp {
        let directory = std::env::var_os("TMPDIR").unwrap_or_else(|| "/tmp".into());
        let name = format!(
            "{}/arinsal-jit-{}-{sequence}",
            directory.to_string_lossy().trim_end_matches('/'),
            std::process::id()
        );
        let fd = open(
            name.as_str(),
            OFlags::RDWR | OFlags::CREATE | OFlags::EXCL | OFlags::CLOEXEC,
            Mode::RUSR | Mode::WUSR,
        )
        .map_err(|error| ExecError::MappingFailed(error.into()))?;
        Ok((fd, name, true))
    } else {
        let name = format!("/arinsal-jit-{}-{sequence}", std::process::id());
        let fd = shm::open(
            name.as_str(),
            shm::OFlags::RDWR | shm::OFlags::CREATE | shm::OFlags::EXCL,
            Mode::RUSR | Mode::WUSR,
        )
        .map_err(|error| ExecError::MappingFailed(error.into()))?;
        Ok((fd, name, false))
    }
}

// x86 instruction and data caches are coherent, so publishing RX after an RW-alias write needs
// no cache invalidation. macOS x86 uses asmjit's mach_vm_remap path above; Linux uses shared fd maps.

/// `beamasm_unseal_module`: nothing to change with the dual (or `mach_vm_remap`) mapping of
/// x86-64, whose writable view stays writable (`VirtMem::protect_jit_memory` is a no-op there).
// Port of erts/emulator/beam/jit/beam_jit_main.cpp:430-438 (beamasm_unseal_module), OTP-29.1.1.
pub fn beamasm_unseal_module(
    _executable_region: *const u8,
    _writable_region: *mut u8,
    _size: usize,
) {
}

/// `beamasm_seal_module`, the counterpart of [`beamasm_unseal_module`].
// Port of erts/emulator/beam/jit/beam_jit_main.cpp:440-448 (beamasm_seal_module), OTP-29.1.1.
pub fn beamasm_seal_module(_executable_region: *const u8, _writable_region: *mut u8, _size: usize) {
}

/// `beamasm_flush_icache(address, size)`: x86-64 keeps the instruction cache coherent.
// Port of erts/emulator/beam/jit/beam_jit_main.cpp:450-485 (beamasm_flush_icache), OTP-29.1.1.
pub fn beamasm_flush_icache(_address: *const u8, _size: usize) {}

#[cfg(test)]
mod tests {
    use super::raw::enter;
    use super::{CodeMemory, ExecError};

    #[cfg(target_arch = "x86_64")]
    #[test]
    fn writes_through_rw_alias_and_executes_through_rx_alias() {
        super::pick_allocator(false).unwrap();
        let mut memory = CodeMemory::new(16).unwrap();
        similar_asserts::assert_eq!(memory.as_ptr() == memory.as_rw_ptr(), false);
        memory.write(0, &[0xb8, 42, 0, 0, 0, 0xc3]).unwrap();
        let function: extern "C" fn() -> u32 = enter(&memory);
        similar_asserts::assert_eq!(function(), 42);
    }

    /// x86_64 counterpart of `arinsal_a64` `test_exec_add_execute_patch_sub`: write, execute,
    /// patch through the RW alias, execute again. Dual mapping keeps RX executable (asmjit
    /// `VirtMem::alloc_dual_mapping`); x86 caches are coherent so no icache flush is needed.
    #[cfg(target_arch = "x86_64")]
    #[test]
    fn write_execute_patch_execute() {
        super::pick_allocator(false).unwrap();
        let mut memory = CodeMemory::new(16).unwrap();
        memory.write(0, &[0xb8, 42, 0, 0, 0, 0xc3]).unwrap();
        let function: extern "C" fn() -> u32 = enter(&memory);
        similar_asserts::assert_eq!(function(), 42);
        memory.write(0, &[0xb8, 7, 0, 0, 0, 0xc3]).unwrap();
        similar_asserts::assert_eq!(function(), 7);
    }

    /// x86_64 counterpart of `arinsal_a64` `test_multithreaded_execution`.
    #[cfg(target_arch = "x86_64")]
    #[test]
    fn multithreaded_execution() {
        super::pick_allocator(false).unwrap();
        use std::sync::Arc;
        use std::thread;

        let mut memory = CodeMemory::new(16).unwrap();
        // `mov eax, edi; add eax, esi; ret` — SysV: first two args in edi/esi, return in eax.
        memory.write(0, &[0x89, 0xf8, 0x01, 0xf0, 0xc3]).unwrap();
        let function: extern "C" fn(u32, u32) -> u32 = enter(&memory);
        let memory = Arc::new(memory);
        let handles: Vec<_> = (0..8)
            .map(|i| {
                let _keep = Arc::clone(&memory);
                thread::spawn(move || {
                    for j in 0..1000_u32 {
                        similar_asserts::assert_eq!(function(i, j), i + j);
                    }
                })
            })
            .collect();
        for handle in handles {
            handle.join().expect("thread panicked");
        }
    }

    #[test]
    fn allocator_reuses_a_released_span() {
        super::pick_allocator(false).unwrap();
        let first = CodeMemory::new(16).unwrap();
        let address = first.as_ptr();
        drop(first);
        let second = CodeMemory::new(16).unwrap();
        similar_asserts::assert_eq!(second.as_ptr(), address);
    }

    #[cfg(target_arch = "x86_64")]
    #[test]
    fn single_mapped_allocator_shares_rx_and_rw_and_executes() {
        super::pick_allocator(true).unwrap();
        let mut memory = CodeMemory::new(16).unwrap();
        similar_asserts::assert_eq!(memory.as_ptr(), memory.as_rw_ptr());
        memory.write(0, &[0xb8, 42, 0, 0, 0, 0xc3]).unwrap();
        let function: extern "C" fn() -> u32 = enter(&memory);
        similar_asserts::assert_eq!(function(), 42);
        memory.write(0, &[0xb8, 9, 0, 0, 0, 0xc3]).unwrap();
        similar_asserts::assert_eq!(function(), 9);
    }

    #[test]
    fn rejects_empty_mapping_and_out_of_bounds_write() {
        super::pick_allocator(false).unwrap();
        assert!(matches!(CodeMemory::new(0), Err(ExecError::InvalidSize)));
        let mut memory = CodeMemory::new(1).unwrap();
        similar_asserts::assert_eq!(memory.capacity(), 64);
        assert!(matches!(
            memory.write(memory.capacity(), &[1]),
            Err(ExecError::OutOfBounds { .. })
        ));
    }
}
