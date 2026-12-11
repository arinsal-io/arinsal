//! Executable memory: MAP_JIT, W^X toggling and instruction-cache flush.
//!
//! Port of OTP 29.1.1 `erts/emulator/beam/jit/beam_jit_main.cpp` allocator setup,
//! macOS single-mapping path (task 3 of `priv-docs/arch/beamasm-port.md`).

use core::fmt;
use std::sync::Mutex;

#[allow(unsafe_code)]
mod raw;
use raw::get_page_size;
pub use raw::{beamasm_flush_icache, beamasm_purge_module, init_cache_info, write_code};

const JIT_BLOCK_SIZE: usize = DEFAULT_CAPACITY;

struct JitAllocator {
    blocks: Vec<Option<CodeMemory>>,
    single_mapped: bool,
}

/// Alignment in bytes for each allocated code block (AArch64 16-byte alignment).
pub const CODE_ALIGNMENT: usize = 16;

/// Default capacity for executable code memory (32 MB).
// Port of erts/emulator/beam/jit/beam_jit_main.cpp:216, OTP-29.1.1
pub const DEFAULT_CAPACITY: usize = 32 * 1024 * 1024;

/// Errors that can occur during executable memory operations.
#[derive(Debug)]
pub enum ExecError {
    /// Memory allocation via `mmap` failed.
    MmapFailed(std::io::Error),
    /// Memory protection change via `mprotect` failed.
    MprotectFailed(std::io::Error),
    /// An invalid size was requested (e.g. 0 or overflow).
    InvalidSize(&'static str),
    /// The requested allocation exceeds remaining capacity.
    OutOfMemory { requested: usize, available: usize },
    /// The requested offset and length exceed memory capacity.
    OutOfBounds {
        offset: usize,
        len: usize,
        capacity: usize,
    },
    /// The requested block was not found in registered allocations.
    BlockNotFound(usize),
    /// Single-mapped RWX memory was explicitly requested (`+JMsingle`/`+JPperf`) and failed.
    SingleMappingFailed,
}

impl fmt::Display for ExecError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MmapFailed(err) => write!(f, "mmap failed: {err}"),
            Self::MprotectFailed(err) => write!(f, "mprotect failed: {err}"),
            Self::InvalidSize(msg) => write!(f, "invalid size: {msg}"),
            Self::OutOfMemory {
                requested,
                available,
            } => {
                write!(
                    f,
                    "out of code memory: requested {requested} bytes, available {available} bytes"
                )
            }
            Self::OutOfBounds {
                offset,
                len,
                capacity,
            } => {
                write!(
                    f,
                    "code memory access out of bounds: range [{offset}..{}) exceeds capacity {capacity}",
                    offset + len
                )
            }
            Self::BlockNotFound(offset) => {
                write!(f, "no allocated code block found at offset {offset}")
            }
            Self::SingleMappingFailed => f.write_str(
                "jit: Failed to allocate executable+writable memory. Either allow this or disable both the '+JPperf' and '+JMsingle' options.",
            ),
        }
    }
}

impl std::error::Error for ExecError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::MmapFailed(err) | Self::MprotectFailed(err) => Some(err),
            _ => None,
        }
    }
}

impl From<ExecError> for std::io::Error {
    fn from(err: ExecError) -> Self {
        match err {
            ExecError::MmapFailed(io_err) | ExecError::MprotectFailed(io_err) => io_err,
            ExecError::OutOfMemory { .. } => {
                Self::new(std::io::ErrorKind::OutOfMemory, err.to_string())
            }
            ExecError::InvalidSize(_) | ExecError::OutOfBounds { .. } => {
                Self::new(std::io::ErrorKind::InvalidInput, err.to_string())
            }
            ExecError::BlockNotFound(_) => Self::new(std::io::ErrorKind::NotFound, err.to_string()),
            ExecError::SingleMappingFailed => {
                Self::new(std::io::ErrorKind::PermissionDenied, err.to_string())
            }
        }
    }
}

/// Metadata describing an allocated code block.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CodeBlock {
    /// Byte offset of the block from the start of the code memory region.
    pub offset: usize,
    /// Size of the block in bytes.
    pub size: usize,
}

/// A region of executable virtual memory for JIT-compiled machine code.
///
/// On macOS (AArch64), memory is reserved with `PROT_READ | PROT_WRITE | PROT_EXEC`
/// and `MAP_PRIVATE | MAP_ANON | MAP_JIT`. W^X protection is toggled per thread using
/// `pthread_jit_write_protect_np`.
///
/// On Linux, memory is dual-mapped as asmjit's `JitAllocator` with `kUseDualMapping` does it
/// for erts: one shared memory object mapped `PROT_READ | PROT_EXEC` (executed) and again
/// `PROT_READ | PROT_WRITE` (written). The executable view never changes protection, so other
/// threads keep running code on a page while it is patched (`erts_asm_bp_set_flag(ci_rw,
/// ci_exec, ..)`).
pub struct CodeMemory {
    ptr: *mut u8,
    /// The writable alias of `ptr` (erts `writable_region`); `ptr` itself on macOS.
    rw: *mut u8,
    capacity: usize,
    used: usize,
    blocks: Vec<CodeBlock>,
    base_offset: usize,
    backing_index: usize,
    backing: Option<&'static Mutex<JitAllocator>>,
    free_ranges: Vec<CodeBlock>,
}

impl CodeMemory {
    /// Reserves a code span of at least `capacity` bytes from the process JIT allocator.
    ///
    /// The actual capacity is rounded up to the system page size.
    pub fn new(capacity: usize) -> Result<Self, ExecError> {
        if capacity == 0 {
            return Err(ExecError::InvalidSize("capacity must be non-zero"));
        }

        let page_size = get_page_size();
        let mapped_size = (capacity + (page_size - 1)) & !(page_size - 1);
        let pool = raw::allocator();
        let mut allocator = pool
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let single_mapped = allocator.single_mapped;
        let blocks = &mut allocator.blocks;
        for (index, backing) in blocks.iter_mut().enumerate() {
            let Some(backing) = backing else {
                continue;
            };
            let block = backing.allocate(mapped_size);
            match block {
                Ok(block) => {
                    let ptr = backing.ptr.wrapping_add(block.offset);
                    let rw = backing.rw.wrapping_add(block.offset);
                    return Ok(Self::from_shared(pool, index, block, ptr, rw));
                }
                Err(ExecError::OutOfMemory { .. }) => continue,
                Err(error) => return Err(error),
            }
        }

        // Port of erts/emulator/beam/jit/beam_jit_main.cpp:216 and
        // erts/emulator/asmjit/core/jitallocator.cpp (JitAllocator_new_block), OTP-29.1.1.
        let index = if let Some(index) = blocks.iter().position(Option::is_none) {
            blocks[index] = Some(Self::new_mapping(
                JIT_BLOCK_SIZE.max(mapped_size),
                single_mapped,
            )?);
            index
        } else {
            blocks.push(Some(Self::new_mapping(
                JIT_BLOCK_SIZE.max(mapped_size),
                single_mapped,
            )?));
            blocks.len() - 1
        };
        let region = blocks[index].as_mut().expect("new JIT block was inserted");
        let block = region.allocate(mapped_size)?;
        let ptr = region.ptr.wrapping_add(block.offset);
        let rw = region.rw.wrapping_add(block.offset);
        Ok(Self::from_shared(pool, index, block, ptr, rw))
    }

    fn from_shared(
        backing: &'static Mutex<JitAllocator>,
        backing_index: usize,
        block: CodeBlock,
        ptr: *mut u8,
        rw: *mut u8,
    ) -> Self {
        Self {
            ptr,
            rw,
            capacity: block.size,
            used: 0,
            blocks: Vec::new(),
            base_offset: block.offset,
            backing_index,
            backing: Some(backing),
            free_ranges: Vec::new(),
        }
    }

    fn new_mapping(capacity: usize, single_mapped: bool) -> Result<Self, ExecError> {
        let page_size = get_page_size();
        let mapped_size = (capacity + (page_size - 1)) & !(page_size - 1);

        let (ptr, rw) = raw::map_memory(mapped_size, single_mapped)?;

        Ok(Self {
            ptr,
            rw,
            capacity: mapped_size,
            used: 0,
            blocks: Vec::new(),
            base_offset: 0,
            backing_index: 0,
            backing: None,
            free_ranges: Vec::new(),
        })
    }

    /// Bump-allocates a code block with 16-byte alignment, returning its byte offset.
    pub fn alloc(&mut self, size: usize) -> Result<usize, ExecError> {
        let block = self.allocate(size)?;
        Ok(block.offset)
    }

    /// Allocates a code block with 16-byte alignment, reusing released spans when available.
    // Port of erts/emulator/asmjit/core/jitallocator.cpp:888-1009 (JitAllocator::alloc/release), OTP-29.1.1.
    pub fn allocate(&mut self, size: usize) -> Result<CodeBlock, ExecError> {
        if size == 0 {
            return Err(ExecError::InvalidSize("block size must be non-zero"));
        }

        let reusable = self.free_ranges.iter().position(|range| range.size >= size);
        if let Some(index) = reusable {
            let range = self.free_ranges.remove(index);
            let block = CodeBlock {
                offset: range.offset,
                size,
            };
            let remainder = range.size - size;
            if remainder != 0 {
                self.free_ranges.push(CodeBlock {
                    offset: range.offset + size,
                    size: remainder,
                });
            }
            self.blocks.push(block);
            return Ok(block);
        }

        let aligned_offset = (self.used + (CODE_ALIGNMENT - 1)) & !(CODE_ALIGNMENT - 1);
        let new_used = aligned_offset
            .checked_add(size)
            .ok_or(ExecError::InvalidSize("block size overflow"))?;

        if new_used > self.capacity {
            return Err(ExecError::OutOfMemory {
                requested: size,
                available: self.capacity.saturating_sub(aligned_offset),
            });
        }

        self.used = new_used;
        let block = CodeBlock {
            offset: aligned_offset,
            size,
        };
        self.blocks.push(block);
        Ok(block)
    }

    fn release(&mut self, offset: usize, size: usize) {
        self.blocks
            .retain(|block| block.offset != offset || block.size != size);
        self.free_ranges.push(CodeBlock { offset, size });
        self.free_ranges.sort_unstable_by_key(|range| range.offset);
        let mut merged: Vec<CodeBlock> = Vec::with_capacity(self.free_ranges.len());
        for range in self.free_ranges.drain(..) {
            if let Some(last) = merged.last_mut()
                && last.offset + last.size == range.offset
            {
                last.size += range.size;
            } else {
                merged.push(range);
            }
        }
        self.free_ranges = merged;
        while let Some(last) = self.free_ranges.last()
            && last.offset + last.size == self.used
        {
            self.used = last.offset;
            self.free_ranges.pop();
        }
    }

    /// Modifies the registered block starting at `offset` using closure `f`.
    pub fn write_block<R>(
        &mut self,
        offset: usize,
        f: impl FnOnce(&mut [u8]) -> R,
    ) -> Result<R, ExecError> {
        let size = self
            .block_size(offset)
            .ok_or(ExecError::BlockNotFound(offset))?;
        self.write(offset, size, f)
    }

    /// Copies `bytes` into code memory at `offset` and invalidates the instruction cache.
    pub fn write_bytes(&mut self, offset: usize, bytes: &[u8]) -> Result<(), ExecError> {
        self.write(offset, bytes.len(), |dest| {
            dest.copy_from_slice(bytes);
        })
    }

    /// Flushes the instruction cache for all used code memory.
    pub fn flush_all(&self) -> Result<(), ExecError> {
        self.flush(0, self.used)
    }

    /// Returns a typed entry handle to an allocated code block.
    ///
    /// The handle borrows this mapping, keeping its code alive while it is used.
    pub fn entry<F>(&self, offset: usize) -> Entry<'_, F> {
        assert!(
            self.block_size(offset).is_some(),
            "entry must start at an allocated block"
        );
        assert!(
            offset < self.capacity,
            "entry offset {offset} exceeds capacity {}",
            self.capacity
        );
        assert_eq!(
            offset % 4,
            0,
            "instruction entry at offset {offset} must be at least 4-byte aligned"
        );
        assert_eq!(
            core::mem::size_of::<F>(),
            core::mem::size_of::<*const ()>(),
            "type F must be pointer-sized"
        );

        Entry {
            memory: self,
            offset,
            _signature: core::marker::PhantomData,
        }
    }

    /// Returns the total capacity of the mapped memory region in bytes.
    #[must_use]
    pub fn capacity(&self) -> usize {
        self.capacity
    }

    /// Returns the number of bytes bump-allocated so far.
    #[must_use]
    pub fn used(&self) -> usize {
        self.used
    }

    /// Returns the remaining available capacity before out-of-memory.
    #[must_use]
    pub fn remaining(&self) -> usize {
        self.capacity.saturating_sub(self.used)
    }

    /// Returns all registered allocated blocks.
    #[must_use]
    pub fn blocks(&self) -> &[CodeBlock] {
        &self.blocks
    }

    /// Returns the size of the block allocated at `offset`, if registered.
    #[must_use]
    pub fn block_size(&self, offset: usize) -> Option<usize> {
        self.blocks
            .iter()
            .find(|b| b.offset == offset)
            .map(|b| b.size)
    }

    /// Returns a raw pointer to the base of the code memory region.
    #[must_use]
    pub fn as_ptr(&self) -> *const u8 {
        self.ptr
    }

    /// Returns a raw pointer to the writable alias of the code memory region.
    #[must_use]
    pub fn as_rw_ptr(&self) -> *const u8 {
        self.rw
    }

    /// Gives up the handle of a span of the process JIT allocator: the span stays allocated,
    /// owned by its executable address (erts' `executable_region`), until
    /// [`CodeMemory::from_raw`] takes it back. Returns the executable and the writable address
    /// (`writable_region`).
    pub fn into_raw(self) -> (*const u8, *mut u8) {
        debug_assert!(
            self.backing.is_some(),
            "a span of the process JIT allocator"
        );
        let mut span = core::mem::ManuallyDrop::new(self);
        // The span itself stays with the allocator; its handle's own allocations go.
        drop(core::mem::take(&mut span.blocks));
        drop(core::mem::take(&mut span.free_ranges));
        (span.ptr, span.rw)
    }

    /// Returns a raw pointer to code memory at `offset`.
    ///
    /// # Panics
    /// Panics if `offset >= self.capacity`.
    #[must_use]
    pub fn ptr_at(&self, offset: usize) -> *const u8 {
        assert!(
            offset < self.capacity,
            "offset {offset} exceeds capacity {}",
            self.capacity
        );
        // SAFETY: offset is within capacity.
        self.as_ptr().wrapping_add(offset)
    }
}

/// A typed, mapping-borrowing handle for generated native code.
pub struct Entry<'a, F> {
    memory: &'a CodeMemory,
    offset: usize,
    _signature: core::marker::PhantomData<F>,
}

impl Drop for CodeMemory {
    fn drop(&mut self) {
        if let Some(backing) = &self.backing {
            let mut allocator = backing
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            allocator.release_span(self.backing_index, self.base_offset, self.capacity);
        } else if !self.ptr.is_null() {
            self.unmap();
        }
    }
}

impl JitAllocator {
    // Port of erts/emulator/asmjit/core/jitallocator.cpp (JitAllocator::query), OTP-29.1.1.
    fn query(&self, rx: *const u8) -> Result<(usize, CodeBlock, *mut u8), ExecError> {
        let (index, region) = self
            .blocks
            .iter()
            .enumerate()
            .find_map(|(index, region)| {
                let region = region.as_ref()?;
                let start = region.ptr as usize;
                (start..start + region.capacity)
                    .contains(&(rx as usize))
                    .then_some((index, region))
            })
            .ok_or(ExecError::BlockNotFound(rx as usize))?;
        let offset = rx as usize - region.ptr as usize;
        let size = region
            .block_size(offset)
            .ok_or(ExecError::BlockNotFound(rx as usize))?;
        Ok((
            index,
            CodeBlock { offset, size },
            region.rw.wrapping_add(offset),
        ))
    }

    // Port of erts/emulator/asmjit/core/jitallocator.cpp (JitAllocator::release), OTP-29.1.1.
    fn release_span(&mut self, index: usize, offset: usize, size: usize) {
        if let Some(region) = self.blocks[index].as_mut() {
            region.release(offset, size);
        }
        let empty_count = self
            .blocks
            .iter()
            .filter(|region| region.as_ref().is_some_and(|region| region.used == 0))
            .count();
        if empty_count > 1 && self.blocks[index].is_some() {
            self.blocks[index] = None;
        }
    }
}

/// Selects the process-wide JIT allocator mapping mode: on macOS AArch64, `MAP_JIT` single
/// mapping is always used; on Linux, dual-mapped W^X is used by default (with single-mapped RWX
/// fallback), or single-mapped RWX is forced when `single_map` is true (`+JMsingle`/`+JPperf`).
// Port of erts/emulator/beam/jit/beam_jit_main.cpp:155-243 (create_allocator, pick_allocator),
// OTP-29.1.1.
pub fn pick_allocator(single_map: bool) -> Result<(), ExecError> {
    let single_map = single_map || cfg!(target_os = "macos");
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

// Port of erts/emulator/beam/jit/beam_jit_main.cpp:155 (create_allocator), OTP-29.1.1.
fn create_allocator(single_mapped: bool) -> Result<(JitAllocator, bool), ExecError> {
    let mut block = CodeMemory::new_mapping(JIT_BLOCK_SIZE, single_mapped)?;
    let span = block.allocate(1)?;
    let actual_single = block.ptr == block.rw;
    block.release(span.offset, span.size);
    Ok((
        JitAllocator {
            blocks: vec![Some(block)],
            single_mapped,
        },
        actual_single,
    ))
}

/// `beamasm_unseal_module`: the module's code becomes writable for this thread
/// (`VirtMem::protect_jit_memory(kReadWrite)`; the `MAP_JIT` write toggle on macOS, nothing
/// with the dual mapping of Linux).
// Port of erts/emulator/beam/jit/beam_jit_main.cpp:430-438 (beamasm_unseal_module), OTP-29.1.1.
pub fn beamasm_unseal_module(
    _executable_region: *const u8,
    _writable_region: *mut u8,
    _size: usize,
) {
    #[cfg(target_os = "macos")]
    raw::protect_jit_memory(false);
}

/// `beamasm_seal_module`: the module's code goes back to read+execute for this thread
/// (`VirtMem::protect_jit_memory(kReadExecute)`).
// Port of erts/emulator/beam/jit/beam_jit_main.cpp:440-448 (beamasm_seal_module), OTP-29.1.1.
pub fn beamasm_seal_module(_executable_region: *const u8, _writable_region: *mut u8, _size: usize) {
    #[cfg(target_os = "macos")]
    raw::protect_jit_memory(true);
}
