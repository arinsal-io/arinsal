//! Executable memory: MAP_JIT, W^X toggling and instruction-cache flush.
//!
//! Port of OTP 29.1.1 `erts/emulator/beam/jit/beam_jit_main.cpp` allocator setup,
//! macOS single-mapping path (task 3 of `priv-docs/arch/beamasm-port.md`).

use core::fmt;
#[cfg(not(target_os = "macos"))]
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

const JIT_BLOCK_SIZE: usize = DEFAULT_CAPACITY;
type JitPool = Arc<Mutex<Vec<Option<CodeMemory>>>>;
static JIT_BLOCKS: OnceLock<JitPool> = OnceLock::new();
#[cfg(not(target_os = "macos"))]
static SINGLE_MAPPED: AtomicBool = AtomicBool::new(false);

unsafe extern "C" {
    #[cfg(target_os = "macos")]
    fn sys_icache_invalidate(start: *mut libc::c_void, len: libc::size_t);
    #[cfg(not(target_os = "macos"))]
    fn __clear_cache(start: *mut libc::c_void, end: *mut libc::c_void);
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
    backing: Option<JitPool>,
    free_ranges: Vec<CodeBlock>,
}

// SAFETY: Moving the handle preserves its stable mapping; shared-region access is serialized by its mutex.
unsafe impl Send for CodeMemory {}

// SAFETY: Shared metadata is immutable, and the backing mapping is never unmapped while a handle exists.
unsafe impl Sync for CodeMemory {}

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
        let pools = JIT_BLOCKS
            .get_or_init(|| Arc::new(Mutex::new(Vec::new())))
            .clone();
        let mut blocks = pools
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for (index, backing) in blocks.iter_mut().enumerate() {
            let Some(backing) = backing else {
                continue;
            };
            let block = backing.allocate(mapped_size);
            match block {
                Ok(block) => {
                    let ptr = backing.ptr.wrapping_add(block.offset);
                    let rw = backing.rw.wrapping_add(block.offset);
                    return Ok(Self::from_shared(pools.clone(), index, block, ptr, rw));
                }
                Err(ExecError::OutOfMemory { .. }) => continue,
                Err(error) => return Err(error),
            }
        }

        // Port of erts/emulator/beam/jit/beam_jit_main.cpp:216 and
        // erts/emulator/asmjit/core/jitallocator.cpp (JitAllocator_new_block), OTP-29.1.1.
        let index = if let Some(index) = blocks.iter().position(Option::is_none) {
            blocks[index] = Some(Self::new_mapping(JIT_BLOCK_SIZE.max(mapped_size))?);
            index
        } else {
            blocks.push(Some(Self::new_mapping(JIT_BLOCK_SIZE.max(mapped_size))?));
            blocks.len() - 1
        };
        let region = blocks[index].as_mut().expect("new JIT block was inserted");
        let block = region.allocate(mapped_size)?;
        let ptr = region.ptr.wrapping_add(block.offset);
        let rw = region.rw.wrapping_add(block.offset);
        Ok(Self::from_shared(pools.clone(), index, block, ptr, rw))
    }

    fn from_shared(
        backing: JitPool,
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

    fn new_mapping(capacity: usize) -> Result<Self, ExecError> {
        let page_size = get_page_size();
        let mapped_size = (capacity + (page_size - 1)) & !(page_size - 1);

        #[cfg(target_os = "macos")]
        // SAFETY: mmap is called with a valid anonymous MAP_JIT configuration and checked result.
        let ptr = unsafe {
            // Port of erts/emulator/beam/jit/beam_jit_main.cpp:188-196, OTP-29.1.1
            let prot = libc::PROT_READ | libc::PROT_WRITE | libc::PROT_EXEC;
            let flags = libc::MAP_PRIVATE | libc::MAP_ANON | libc::MAP_JIT;
            // SAFETY: mmap is called with valid flags, MAP_ANON (-1 fd, 0 offset).
            let p = libc::mmap(core::ptr::null_mut(), mapped_size, prot, flags, -1, 0);
            if p == libc::MAP_FAILED {
                return Err(ExecError::MmapFailed(std::io::Error::last_os_error()));
            }
            p.cast::<u8>()
        };

        #[cfg(target_os = "macos")]
        let rw = ptr;

        #[cfg(not(target_os = "macos"))]
        let (ptr, rw) = if SINGLE_MAPPED.load(Ordering::Relaxed) {
            linux_single_mapping(mapped_size)?
        } else {
            linux_dual_mapping(mapped_size).or_else(|_| {
                let mapped = linux_single_mapping(mapped_size)?;
                SINGLE_MAPPED.store(true, Ordering::Relaxed);
                Ok(mapped)
            })?
        };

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

    /// Modifies code memory in the range `[offset, offset + len)` using closure `f`.
    ///
    /// On macOS, this toggles per-thread JIT write permissions via `pthread_jit_write_protect_np(0)`
    /// and `(1)`. On Linux, the bytes are written through the writable alias of the dual mapping;
    /// the executable view keeps `PROT_READ | PROT_EXEC` throughout. Once written, the instruction
    /// cache for the executable range is flushed.
    pub fn write<R>(
        &mut self,
        offset: usize,
        len: usize,
        f: impl FnOnce(&mut [u8]) -> R,
    ) -> Result<R, ExecError> {
        let end = offset
            .checked_add(len)
            .ok_or(ExecError::InvalidSize("write range overflow"))?;

        if end > self.capacity {
            return Err(ExecError::OutOfBounds {
                offset,
                len,
                capacity: self.capacity,
            });
        }

        if len == 0 {
            return Ok(f(&mut []));
        }

        #[cfg(target_os = "macos")]
        let guard = JitWriteGuard::enter();

        // SAFETY: offset and len are strictly within self.capacity, and `rw` is the writable view
        // of the code (the RW alias on Linux; the MAP_JIT region, write-enabled for this thread
        // by the guard, on macOS).
        let slice = unsafe { core::slice::from_raw_parts_mut(self.rw.add(offset), len) };
        let result = f(slice);

        // Ensure permissions are restored to RX before icache flush.
        #[cfg(target_os = "macos")]
        drop(guard);

        self.flush(offset, len)?;
        Ok(result)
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

    /// Flushes the instruction cache for the range `[offset, offset + len)`.
    pub fn flush(&self, offset: usize, len: usize) -> Result<(), ExecError> {
        let end = offset
            .checked_add(len)
            .ok_or(ExecError::InvalidSize("flush range overflow"))?;

        if end > self.capacity {
            return Err(ExecError::OutOfBounds {
                offset,
                len,
                capacity: self.capacity,
            });
        }

        if len == 0 {
            return Ok(());
        }

        // SAFETY: self.ptr.add(offset) with length len is within mapped bounds.
        flush_icache(self.ptr.wrapping_add(offset), len);
        Ok(())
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
        drop(span.backing.take());
        drop(core::mem::take(&mut span.blocks));
        drop(core::mem::take(&mut span.free_ranges));
        (span.ptr, span.rw)
    }

    /// Takes back the span [`CodeMemory::into_raw`] gave up, by its executable address, as
    /// `beamasm_purge_module` and the module instance find it (`JitAllocator::query`).
    ///
    /// # Safety
    /// `ptr` came from [`CodeMemory::into_raw`] and is taken back once.
    // Port of erts/emulator/asmjit/core/jitallocator.cpp:1128-1160 (JitAllocator::query),
    // OTP-29.1.1.
    pub unsafe fn from_raw(ptr: *const u8) -> Result<Self, ExecError> {
        let pools = JIT_BLOCKS
            .get()
            .ok_or(ExecError::BlockNotFound(ptr as usize))?
            .clone();
        let blocks = pools
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let (index, region) = blocks
            .iter()
            .enumerate()
            .find_map(|(index, region)| {
                let region = region.as_ref()?;
                let start = region.ptr as usize;
                (start..start + region.capacity)
                    .contains(&(ptr as usize))
                    .then_some((index, region))
            })
            .ok_or(ExecError::BlockNotFound(ptr as usize))?;
        let offset = ptr as usize - region.ptr as usize;
        let size = region
            .block_size(offset)
            .ok_or(ExecError::BlockNotFound(ptr as usize))?;
        let rw = region.rw.wrapping_add(offset);
        drop(blocks);
        Ok(Self::from_shared(
            pools,
            index,
            CodeBlock { offset, size },
            ptr.cast_mut(),
            rw,
        ))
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

impl<F: Copy> Entry<'_, F> {
    /// Materializes the native function pointer for immediate use.
    ///
    /// The caller must select the ABI represented by `F` to match the emitted code.
    pub fn get(&self) -> F {
        // SAFETY: The entry is within an allocated mapped block; lifetime remains tied to memory.
        unsafe {
            let ptr = self.memory.ptr_at(self.offset);
            core::mem::transmute_copy(&ptr)
        }
    }
}

impl Drop for CodeMemory {
    fn drop(&mut self) {
        if let Some(backing) = &self.backing {
            let mut blocks = backing
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(region) = blocks[self.backing_index].as_mut() {
                region.release(self.base_offset, self.capacity);
            }
            let empty_count = blocks
                .iter()
                .filter(|region| region.as_ref().is_some_and(|region| region.used == 0))
                .count();
            if empty_count > 1 && blocks[self.backing_index].is_some() {
                blocks[self.backing_index] = None;
            }
        } else if !self.ptr.is_null() {
            // SAFETY: self.ptr (and its RW alias self.rw, when distinct) were returned by mmap with
            // capacity self.capacity and have not been unmapped.
            // Port of asmjit `VirtMem::release_dual_mapping` (virtmem.cpp), OTP-29.1.1.
            unsafe {
                libc::munmap(self.ptr.cast(), self.capacity);
                if self.rw != self.ptr {
                    libc::munmap(self.rw.cast(), self.capacity);
                }
            }
        }
    }
}

/// `VirtMem::protect_jit_memory`: this thread's access to the `MAP_JIT` region, read+write
/// (`kReadWrite`) or read+execute (`kReadExecute`).
// Port of erts/emulator/beam/jit/beam_jit_main.cpp:430-448 (protect_jit_memory in
// beamasm_unseal_module / beamasm_seal_module), OTP-29.1.1.
#[cfg(target_os = "macos")]
fn protect_jit_memory(read_execute: bool) {
    // SAFETY: only toggles the calling thread's MAP_JIT access mode.
    unsafe {
        libc::pthread_jit_write_protect_np(i32::from(read_execute));
    }
}

/// RAII guard toggling per-thread JIT write permissions on macOS.
#[cfg(target_os = "macos")]
struct JitWriteGuard;

#[cfg(target_os = "macos")]
impl JitWriteGuard {
    // Port of erts/emulator/beam/jit/beam_jit_common.cpp:128, OTP-29.1.1
    fn enter() -> Self {
        protect_jit_memory(false);
        Self
    }
}

#[cfg(target_os = "macos")]
impl Drop for JitWriteGuard {
    // Port of erts/emulator/beam/jit/beam_jit_main.cpp:447, OTP-29.1.1
    fn drop(&mut self) {
        protect_jit_memory(true);
    }
}

/// Selects the process-wide JIT allocator mapping mode: on macOS AArch64, `MAP_JIT` single
/// mapping is always used; on Linux, dual-mapped W^X is used by default (with single-mapped RWX
/// fallback), or single-mapped RWX is forced when `single_map` is true (`+JMsingle`/`+JPperf`).
// Port of erts/emulator/beam/jit/beam_jit_main.cpp:155-243 (create_allocator, pick_allocator),
// OTP-29.1.1.
pub fn pick_allocator(single_map: bool) -> Result<(), ExecError> {
    #[cfg(target_os = "macos")]
    {
        let _ = single_map;
        Ok(())
    }
    #[cfg(not(target_os = "macos"))]
    {
        let pools = JIT_BLOCKS
            .get_or_init(|| Arc::new(Mutex::new(Vec::new())))
            .clone();
        let mut blocks = pools
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !blocks.is_empty() {
            return Ok(());
        }
        let page_size = get_page_size();
        let mapped_size = (JIT_BLOCK_SIZE + (page_size - 1)) & !(page_size - 1);
        let mapped = if single_map {
            linux_single_mapping(mapped_size).map_err(|_| ExecError::SingleMappingFailed)?
        } else {
            linux_dual_mapping(mapped_size).or_else(|_| linux_single_mapping(mapped_size))?
        };
        let actual_single = mapped.0 == mapped.1;
        if single_map && !actual_single {
            // SAFETY: both views were just mapped with `mapped_size`.
            unsafe {
                libc::munmap(mapped.0.cast(), mapped_size);
                libc::munmap(mapped.1.cast(), mapped_size);
            }
            return Err(ExecError::SingleMappingFailed);
        }
        SINGLE_MAPPED.store(actual_single, Ordering::Relaxed);
        blocks.push(Some(CodeMemory {
            ptr: mapped.0,
            rw: mapped.1,
            capacity: mapped_size,
            used: 0,
            blocks: Vec::new(),
            base_offset: 0,
            backing_index: 0,
            backing: None,
            free_ranges: Vec::new(),
        }));
        Ok(())
    }
}

/// One single-mapped anonymous RWX region of `size` bytes.
// Port of asmjit `VirtMem::alloc` / `map_memory` (erts/emulator/asmjit/core/virtmem.cpp:857-905),
// selected by erts/emulator/beam/jit/beam_jit_main.cpp:226-229 when `kUseDualMapping` is cleared.
#[cfg(not(target_os = "macos"))]
fn linux_single_mapping(size: usize) -> Result<(*mut u8, *mut u8), ExecError> {
    // SAFETY: anonymous private RWX mapping requested with a page-aligned nonzero size.
    unsafe {
        let prot = libc::PROT_READ | libc::PROT_WRITE | libc::PROT_EXEC;
        let flags = libc::MAP_PRIVATE | libc::MAP_ANONYMOUS;
        let p = libc::mmap(core::ptr::null_mut(), size, prot, flags, -1, 0);
        if p == libc::MAP_FAILED {
            return Err(ExecError::MmapFailed(std::io::Error::last_os_error()));
        }
        let ptr = p.cast::<u8>();
        Ok((ptr, ptr))
    }
}

/// The executable and writable views of one shared memory object of `size` bytes.
// Port of asmjit `VirtMem::alloc_dual_mapping` / `alloc_dual_mapping_using_file` and
// `AnonymousMemory::open` (erts/emulator/asmjit/core/virtmem.cpp), as selected by
// erts/emulator/beam/jit/beam_jit_main.cpp (`JitAllocatorOptions::kUseDualMapping`), OTP-29.1.1.
#[cfg(not(target_os = "macos"))]
fn linux_dual_mapping(size: usize) -> Result<(*mut u8, *mut u8), ExecError> {
    // SAFETY: memfd_create/ftruncate/mmap/close are called with a valid name, descriptor and
    // size; every result is checked, and partial results are released on failure.
    unsafe {
        let name = c"vmem".as_ptr();
        // MFD_EXEC (Linux 6.3+) marks the object executable under vm.memfd_noexec; older
        // kernels reject the unknown flag with EINVAL (asmjit `get_mfd_exec_flag`).
        let mut fd = libc::memfd_create(name, libc::MFD_CLOEXEC | libc::MFD_EXEC);
        if fd < 0 && std::io::Error::last_os_error().raw_os_error() == Some(libc::EINVAL) {
            fd = libc::memfd_create(name, libc::MFD_CLOEXEC);
        }
        if fd < 0 {
            return Err(ExecError::MmapFailed(std::io::Error::last_os_error()));
        }
        let mapped = (|| {
            if libc::ftruncate(fd, size as libc::off_t) != 0 {
                return Err(ExecError::MmapFailed(std::io::Error::last_os_error()));
            }
            let map = |prot| {
                let p = libc::mmap(core::ptr::null_mut(), size, prot, libc::MAP_SHARED, fd, 0);
                if p == libc::MAP_FAILED {
                    Err(ExecError::MmapFailed(std::io::Error::last_os_error()))
                } else {
                    Ok(p.cast::<u8>())
                }
            };
            let rx = map(libc::PROT_READ | libc::PROT_EXEC)?;
            match map(libc::PROT_READ | libc::PROT_WRITE) {
                Ok(rw) => Ok((rx, rw)),
                Err(error) => {
                    libc::munmap(rx.cast(), size);
                    Err(error)
                }
            }
        })();
        // The mappings keep the memory object alive.
        libc::close(fd);
        mapped
    }
}

/// Flushes the CPU instruction cache for the memory range `[ptr, ptr + len)`.
#[cfg(target_os = "macos")]
// Port of erts/emulator/beam/jit/beam_jit_main.cpp:459-460, OTP-29.1.1
fn flush_icache(ptr: *mut u8, len: usize) {
    // SAFETY: sys_icache_invalidate invalidates instruction cache across all cores on Apple Silicon.
    unsafe {
        sys_icache_invalidate(ptr.cast(), len);
    }
}

/// Flushes the CPU instruction cache for the memory range `[ptr, ptr + len)`.
#[cfg(not(target_os = "macos"))]
// Port of erts/emulator/beam/jit/beam_jit_main.cpp:461-485, OTP-29.1.1
fn flush_icache(ptr: *mut u8, len: usize) {
    // On Linux / non-macOS systems, clear cache using libgcc / compiler-rt builtin __clear_cache.
    // SAFETY: __clear_cache clears instruction cache for range [start, end).
    unsafe {
        let start = ptr.cast::<libc::c_void>();
        let end = ptr.add(len).cast::<libc::c_void>();
        __clear_cache(start, end);
    }
}

/// Retrieves the system virtual memory page size in bytes.
fn get_page_size() -> usize {
    // SAFETY: sysconf(_SC_PAGESIZE) is safe to invoke on POSIX systems.
    let sz = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    if sz > 0 { sz as usize } else { 4096 }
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
    protect_jit_memory(false);
}

/// `beamasm_seal_module`: the module's code goes back to read+execute for this thread
/// (`VirtMem::protect_jit_memory(kReadExecute)`).
// Port of erts/emulator/beam/jit/beam_jit_main.cpp:440-448 (beamasm_seal_module), OTP-29.1.1.
pub fn beamasm_seal_module(_executable_region: *const u8, _writable_region: *mut u8, _size: usize) {
    #[cfg(target_os = "macos")]
    protect_jit_memory(true);
}

/// `beamasm_flush_icache(address, size)`: the instruction cache of the code written through
/// the writable view is invalidated before the module is sealed.
// Port of erts/emulator/beam/jit/beam_jit_main.cpp:450-485 (beamasm_flush_icache), OTP-29.1.1.
pub fn beamasm_flush_icache(address: *const u8, size: usize) {
    if size != 0 {
        flush_icache(address.cast_mut(), size);
    }
}

/// `sys_memcpy(erts_writable_code_ptr(inst, rx), bytes)`: a write to loaded code through the
/// writable view `rw` of the executable address `rx`, without a lock, as erts does. The module
/// is unsealed ([`beamasm_unseal_module`]) around the write, and its icache is flushed when it
/// is sealed again.
///
/// # Safety
/// `rx` and `rw` are the two views of the same `bytes.len()` bytes of a live span (see
/// [`CodeMemory::into_raw`]) of an unsealed module, and no other thread writes the range
/// meanwhile: the caller holds the code modification permission or the code load permission,
/// as erts requires of every writer of loaded code.
// Port of erts/emulator/beam/module.c:177-201 (erts_writable_code_ptr), OTP-29.1.1.
pub unsafe fn write_code(rx: *const u8, rw: *mut u8, bytes: &[u8]) {
    let _ = rx;
    // SAFETY: the caller passes the writable view of `bytes.len()` live bytes of an unsealed
    // module and excludes concurrent writers.
    unsafe { core::ptr::copy_nonoverlapping(bytes.as_ptr(), rw, bytes.len()) };
}
